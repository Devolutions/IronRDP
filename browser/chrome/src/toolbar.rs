//! The tab strip and toolbar with its address field, drawn in memory.
//!
//! The toolbar shows a [`Page`], what the browser reports about its tabs, and the [`AddressField`] it owns. Pointer
//! input reports the buttons it clicks as [`ToolbarCommand`]s, and presses focus or blur the address field the way
//! Chrome's do. Rendering reports the rectangles that changed.
//!
//! The UI tree lives in the thread's rustolonia arena, so a `Toolbar` must stay on the thread that created it.

use std::cell::RefCell;
use std::rc::Rc;

use rustolonia_core::Value;
use rustolonia_core::offscreen::{OffscreenView, PixelRect, PointerButton};
use rustolonia_core::props::p;
use rustolonia_core::tree::{NodeId, with_ui};
use rustolonia_core::value::Transform;

use crate::address::AddressField;
use crate::style::{
    BACK, CLOSE, FORWARD, GLOBE, Hit, INFO, LOCK, PLUS, RELOAD, SPEAKER, SPEAKER_MUTED, SPINNER, STOP, STYLES,
    classify, device_length, install_theme, set, set_class,
};

/// The tab strip and toolbar's height, in device-independent pixels.
pub const BAR_HEIGHT: f64 = 80.0;
/// The tab strip's height, in device-independent pixels.
pub const TAB_STRIP_HEIGHT: f64 = 40.0;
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

/// The page a new tab opens on before the user types an address.
pub const BLANK_PAGE: &str = "about:blank";

/// What a tab's strip entry calls it: its title, else its address while that says more than a blank page.
pub fn strip_title<'a>(title: &'a str, url: &'a str) -> &'a str {
    if !title.is_empty() {
        title
    } else if url == BLANK_PAGE {
        ""
    } else {
        url
    }
}

/// What a click on the toolbar asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarCommand {
    Activate(usize),
    Close(usize),
    NewTab,
    Back,
    Forward,
    Reload,
    Stop,
    /// The sound button of the tab at this index, which mutes or unmutes it.
    ToggleMute(usize),
    /// The zoom badge, which puts the page back to 100%.
    ResetZoom,
    /// The lock or information icon in the address field, which shows how the page is connected.
    SiteInfo,
}

/// Whether a tab makes sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabAudio {
    #[default]
    Silent,
    Playing,
    /// The user muted it; it may still play.
    Muted,
}

/// How the active tab's page is connected, as the address field shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Security {
    /// Not reported: the address field goes by its scheme.
    #[default]
    Unknown,
    Secure,
    NotSecure,
    /// Secure, but parts of the page are not.
    Warning,
    /// The certificate is not valid.
    Dangerous,
    /// A page of the browser itself.
    Internal,
}

/// The toolbar buttons that move through the active tab's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryButton {
    Back,
    Forward,
}

/// A tab as the strip shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabState {
    /// Empty shows as "New Tab".
    pub title: String,
    pub loading: bool,
    pub active: bool,
    pub audio: TabAudio,
}

/// What the browser reports for the tab strip and toolbar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    pub tabs: Vec<TabState>,
    pub can_add_tab: bool,
    /// Back, forward and reload apply to an active tab.
    pub navigable: bool,
    /// The active tab is loading: reload becomes stop.
    pub loading: bool,
    /// The active tab's address, which the address field shows while it has no focus.
    pub url: String,
    /// The active tab failed to load.
    pub error: bool,
    /// The loading indicators' step, `0..SPINNER_STEPS`.
    pub spinner: u32,
    pub security: Security,
    /// The active tab's zoom in percent; 0 and 100 show no badge.
    pub zoom_percent: u32,
    /// How far the active tab loaded, in thousandths, while it loads and reports it.
    pub progress: Option<u32>,
}

/// What the tab strip and toolbar show: the page and the address field.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BarState {
    page: Page,
    address: String,
    focused: bool,
    /// The address selection as (anchor, caret), in characters.
    selection: (usize, usize),
    secure: bool,
}

struct TabNodes {
    button: NodeId,
    title: NodeId,
    icon: NodeId,
    spinner: NodeId,
    audio: NodeId,
    speaker: NodeId,
    muted: NodeId,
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
    zoom: NodeId,
    zoom_text: NodeId,
    progress: NodeId,
}

/// Where a press of the primary button went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    /// No press, or one elsewhere.
    Released,
    /// A button or the focused address field, which keeps the pointer until the release.
    Bar,
    /// The address field, which the press focused; the release has nothing to do.
    Focused,
}

pub struct Toolbar {
    scale: f64,
    width: u32,
    view: OffscreenView,
    nodes: BarNodes,
    commands: Rc<RefCell<Vec<ToolbarCommand>>>,
    page: Page,
    address: AddressField,
    /// What was last pushed to the view, to skip unchanged updates.
    shown: Option<BarState>,
    press: Press,
    /// Whether the view has the pointer.
    hovered: bool,
}

impl Toolbar {
    /// A toolbar `width` device pixels wide at `scale`, drawing text in the system's UI font.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        install_theme();
        let view = OffscreenView::from_xaml(&bar_xaml(), width, device_length(BAR_HEIGHT, scale), scale)
            .map_err(|error| anyhow::anyhow!("invalid chrome markup: {error}"))?;
        let find = |name: &str| {
            view.find(name)
                .ok_or_else(|| anyhow::anyhow!("chrome markup lacks {name}"))
        };
        let tabs = (0..TAB_SLOTS)
            .map(|index| {
                Ok(TabNodes {
                    button: find(&format!("Tab{index}"))?,
                    title: find(&format!("TabTitle{index}"))?,
                    icon: find(&format!("TabIcon{index}"))?,
                    spinner: find(&format!("TabSpinner{index}"))?,
                    audio: find(&format!("TabAudio{index}"))?,
                    speaker: find(&format!("TabSpeaker{index}"))?,
                    muted: find(&format!("TabMuted{index}"))?,
                    close: find(&format!("TabClose{index}"))?,
                    separator: find(&format!("TabSeparator{index}"))?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let nodes = BarNodes {
            tabs,
            new_tab: find("NewTab")?,
            back: find("Back")?,
            forward: find("Forward")?,
            reload: find("Reload")?,
            reload_icon: find("ReloadIcon")?,
            stop_icon: find("StopIcon")?,
            address_box: find("AddressBox")?,
            address: find("Address")?,
            lock: find("Lock")?,
            info: find("Info")?,
            zoom: find("Zoom")?,
            zoom_text: find("ZoomText")?,
            progress: find("Progress")?,
        };
        let commands = Rc::new(RefCell::new(Vec::new()));
        let on = |node: NodeId, command: ToolbarCommand| {
            let commands = Rc::clone(&commands);
            view.on_click(node, move || commands.borrow_mut().push(command));
        };
        for (index, tab) in nodes.tabs.iter().enumerate() {
            on(tab.button, ToolbarCommand::Activate(index));
            on(tab.close, ToolbarCommand::Close(index));
            on(tab.audio, ToolbarCommand::ToggleMute(index));
        }
        on(nodes.zoom, ToolbarCommand::ResetZoom);
        on(find("SiteInfo")?, ToolbarCommand::SiteInfo);
        on(nodes.new_tab, ToolbarCommand::NewTab);
        on(nodes.back, ToolbarCommand::Back);
        on(nodes.forward, ToolbarCommand::Forward);
        // Reload and stop share a button.
        {
            let commands = Rc::clone(&commands);
            let stop_icon = nodes.stop_icon;
            view.on_click(nodes.reload, move || {
                let stopping = with_ui(|ui| ui.get_bool(stop_icon, p::IS_VISIBLE));
                commands.borrow_mut().push(if stopping {
                    ToolbarCommand::Stop
                } else {
                    ToolbarCommand::Reload
                });
            });
        }
        let mut toolbar = Self {
            scale,
            width,
            view,
            nodes,
            commands,
            page: Page::default(),
            address: AddressField::default(),
            shown: None,
            press: Press::Released,
            hovered: false,
        };
        toolbar.view.update();
        Ok(toolbar)
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// The toolbar's height in device pixels.
    pub fn height(&self) -> u32 {
        self.view.pixel_size().1
    }

    /// Draws text in `family`, a font family the font database holds (see [`crate::load_font`]).
    pub fn set_font_family(&mut self, family: &str) {
        let window = self.view.window();
        with_ui(|ui| set(ui, window, p::FONT_FAMILY, Value::from(family)));
        self.view.update();
    }

    /// Changes the width or scale; the next render draws everything.
    pub fn resize(&mut self, width: u32, scale: f64) {
        if width == self.width && scale == self.scale {
            return;
        }
        self.width = width;
        self.scale = scale;
        self.view.resize(width, device_length(BAR_HEIGHT, scale), scale);
        // Tab widths follow the width.
        self.shown = None;
    }

    pub fn address(&self) -> &AddressField {
        &self.address
    }

    /// The address field, whose changes show at the next [`Self::show`] or [`Self::refresh`].
    pub fn address_mut(&mut self) -> &mut AddressField {
        &mut self.address
    }

    /// The page last shown.
    pub fn page(&self) -> &Page {
        &self.page
    }

    /// Shows `page` and the address field.
    pub fn show(&mut self, page: &Page) {
        if &self.page != page {
            self.page = page.clone();
        }
        self.refresh();
    }

    /// Shows the address field's changes.
    pub fn refresh(&mut self) {
        let state = BarState {
            page: self.page.clone(),
            address: self.address.text().to_owned(),
            focused: self.address.focused(),
            selection: self.address.selection(),
            secure: match self.page.security {
                Security::Unknown => self.address.text().starts_with("https://"),
                security => security == Security::Secure,
            },
        };
        if self.shown.as_ref() == Some(&state) {
            return;
        }
        let page = &state.page;
        let logical_width = f64::from(self.width) / self.scale;
        let count = page.tabs.len().min(TAB_SLOTS);
        let room = logical_width - LEFT_MARGIN - NEW_TAB_WIDTH - 8.0;
        let tab_width = (room / count.max(1) as f64).clamp(MIN_TAB_WIDTH, MAX_TAB_WIDTH).floor();
        let previous = self.shown.take();
        let address = self.nodes.address;
        let focused_before = previous.as_ref().is_some_and(|shown| shown.focused);
        with_ui(|ui| {
            for (index, nodes) in self.nodes.tabs.iter().enumerate() {
                let tab = page.tabs.get(index);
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
                    let angle = f64::from(page.spinner % SPINNER_STEPS) * 360.0 / f64::from(SPINNER_STEPS);
                    set(
                        ui,
                        nodes.spinner,
                        p::RENDER_TRANSFORM,
                        Value::Transform(Rc::new(Transform::Rotate { angle })),
                    );
                }
                let close = tab.active || CLOSE_BUTTON_MIN_TAB_WIDTH <= tab_width;
                set(ui, nodes.close, p::IS_VISIBLE, Value::Bool(close));
                set(
                    ui,
                    nodes.audio,
                    p::IS_VISIBLE,
                    Value::Bool(tab.audio != TabAudio::Silent),
                );
                set(
                    ui,
                    nodes.speaker,
                    p::IS_VISIBLE,
                    Value::Bool(tab.audio == TabAudio::Playing),
                );
                set(
                    ui,
                    nodes.muted,
                    p::IS_VISIBLE,
                    Value::Bool(tab.audio == TabAudio::Muted),
                );
                // Separators part inactive tabs from their right neighbour, the new tab button included, as the
                // active tab stands out on its own.
                let next_active = page.tabs.get(index + 1).is_some_and(|next| next.active);
                let separator = !tab.active && !next_active;
                set(ui, nodes.separator, p::IS_VISIBLE, Value::Bool(separator));
            }
            set(ui, self.nodes.new_tab, p::IS_VISIBLE, Value::Bool(page.can_add_tab));
            for button in [self.nodes.back, self.nodes.forward, self.nodes.reload] {
                set(ui, button, p::IS_ENABLED, Value::Bool(page.navigable));
            }
            set(ui, self.nodes.reload_icon, p::IS_VISIBLE, Value::Bool(!page.loading));
            set(ui, self.nodes.stop_icon, p::IS_VISIBLE, Value::Bool(page.loading));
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
            let dangerous = page.security == Security::Dangerous;
            set_class(ui, self.nodes.info, "danger", dangerous);
            set_class(ui, self.nodes.address_box, "error", page.error || dangerous);
            let zoomed = page.zoom_percent != 0 && page.zoom_percent != 100;
            set(
                ui,
                self.nodes.zoom,
                p::IS_VISIBLE,
                Value::Bool(zoomed && !state.focused),
            );
            set(
                ui,
                self.nodes.zoom_text,
                p::TEXT,
                Value::from(format!("{}%", page.zoom_percent).as_str()),
            );
            let progress = page
                .progress
                .filter(|_| page.loading)
                .map(|progress| progress.min(1000));
            set(ui, self.nodes.progress, p::IS_VISIBLE, Value::Bool(progress.is_some()));
            if let Some(progress) = progress {
                // Chrome shows some progress as soon as a load starts.
                let fraction = f64::from(progress.max(80)) / 1000.0;
                set(
                    ui,
                    self.nodes.progress,
                    p::WIDTH,
                    Value::Double((logical_width * fraction).floor()),
                );
            }
            set(ui, address, p::TEXT, Value::from(state.address.as_str()));
        });
        if state.focused != focused_before || previous.is_none() {
            self.view.focus(state.focused.then_some(address), false);
        }
        // Focus can move the caret, so the selection goes in after it.
        let (anchor, caret) = state.selection;
        with_ui(|ui| {
            // A caret index clears the selection, which the selection end then extends from the anchor.
            ui.set(address, p::CARET_INDEX, Value::Int(char_count(anchor)));
            ui.set(address, p::SELECTION_END, Value::Int(char_count(caret)));
        });
        self.shown = Some(state);
        // Hit testing reads the layout, so it must reflect what was just shown.
        self.view.update();
    }

    /// What is at (`x`, `y`) device pixels of the toolbar.
    pub fn hit(&self, x: f64, y: f64) -> Hit {
        classify(&self.view, x, y, Some(self.nodes.address_box))
    }

    /// The enabled back or forward button at (`x`, `y`) device pixels, whose history a secondary press shows.
    pub fn history_button(&self, x: f64, y: f64) -> Option<HistoryButton> {
        let hit = self.view.hit_test(x, y)?;
        let (back, forward) = (self.nodes.back, self.nodes.forward);
        with_ui(|ui| {
            let mut node = Some(hit);
            while let Some(current) = node {
                let button = if current == back {
                    Some(HistoryButton::Back)
                } else if current == forward {
                    Some(HistoryButton::Forward)
                } else {
                    None
                };
                if let Some(button) = button {
                    return ui.get_bool(current, p::IS_ENABLED).then_some(button);
                }
                node = ui.parent(current).or_else(|| ui.node(current).inheritance_parent);
            }
            None
        })
    }

    /// The index of the tab at (`x`, `y`) device pixels, whose menu a secondary press shows.
    pub fn tab_at(&self, x: f64, y: f64) -> Option<usize> {
        let hit = self.view.hit_test(x, y)?;
        with_ui(|ui| {
            let mut node = Some(hit);
            while let Some(current) = node {
                if let Some(index) = self.nodes.tabs.iter().position(|tab| tab.button == current) {
                    return (index < self.page.tabs.len()).then_some(index);
                }
                node = ui.parent(current).or_else(|| ui.node(current).inheritance_parent);
            }
            None
        })
    }

    fn inside(&self, x: f64, y: f64) -> bool {
        let (width, height) = self.view.pixel_size();
        0.0 <= x && x < f64::from(width) && 0.0 <= y && y < f64::from(height)
    }

    /// Moves the pointer to (`x`, `y`) device pixels, which the toolbar follows for hover and for drags that started
    /// on it.
    pub fn pointer_move(&mut self, x: f64, y: f64) {
        if self.press == Press::Bar || self.inside(x, y) {
            self.hovered = true;
            self.view.pointer_move(x, y);
            self.sync_selection();
        } else {
            self.pointer_leave();
        }
    }

    /// The pointer left the toolbar.
    pub fn pointer_leave(&mut self) {
        if self.press == Press::Bar {
            return;
        }
        if std::mem::take(&mut self.hovered) {
            self.view.pointer_leave();
        }
    }

    /// Whether a button pressed on the toolbar is still down.
    pub fn has_capture(&self) -> bool {
        self.press == Press::Bar
    }

    /// Whether the primary button went down on the toolbar, which then also takes its release.
    pub fn pressed(&self) -> bool {
        self.press != Press::Released
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels, and returns what that clicked.
    ///
    /// Tabs activate as they are pressed, other buttons when released over them. A press anywhere but the address
    /// field blurs it; a press on it focuses it with everything selected, and once it has focus, presses and drags
    /// place the caret and select.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool) -> Vec<ToolbarCommand> {
        if !pressed {
            match std::mem::replace(&mut self.press, Press::Released) {
                Press::Released => {}
                Press::Focused => self.pointer_move(x, y),
                Press::Bar => {
                    self.view.pointer_button(x, y, PointerButton::Left, false);
                    self.sync_selection();
                }
            }
            return std::mem::take(&mut *self.commands.borrow_mut());
        }
        let hit = self.hit(x, y);
        if hit == Hit::Address && !self.address.focused() {
            self.address.focus();
            self.refresh();
            self.press = Press::Focused;
            self.pointer_move(x, y);
            return Vec::new();
        }
        if hit != Hit::Address {
            let url = self.page.url.clone();
            self.address.blur(&url);
            self.refresh();
        }
        self.press = Press::Bar;
        self.hovered = true;
        self.view.pointer_move(x, y);
        self.view.pointer_button(x, y, PointerButton::Left, true);
        self.sync_selection();
        std::mem::take(&mut *self.commands.borrow_mut())
    }

    /// Takes the selection pointer input made in the address field.
    fn sync_selection(&mut self) {
        if !self.address.focused() {
            return;
        }
        let address = self.nodes.address;
        let (anchor, caret) = with_ui(|ui| {
            let index = |prop| usize::try_from(ui.get_i64(address, prop)).unwrap_or(0);
            (index(p::SELECTION_START), index(p::SELECTION_END))
        });
        self.address.set_selection(anchor, caret);
    }

    /// Renders the toolbar into `target`, BGRA rows of `stride` bytes, and returns what changed.
    pub fn render(&mut self, target: &mut [u8], stride: usize) -> Vec<PixelRect> {
        self.view.render(target, stride)
    }

    /// Draws the whole toolbar into `target`, leaving what [`Self::render`] tracks alone.
    pub fn snapshot(&mut self, target: &mut [u8], stride: usize) {
        self.view.snapshot(target, stride);
    }

    /// Makes the next render draw everything, for a frame that was recomposed.
    pub fn invalidate(&mut self) {
        self.view.invalidate();
    }
}

/// A character index as the text box stores it.
fn char_count(index: usize) -> i64 {
    i64::try_from(index).unwrap_or(i64::MAX)
}

fn tab_xaml(index: usize) -> String {
    format!(
        r##"
      <Button Name="Tab{index}" Classes="chrome tab" IsVisible="False">
        <Grid ColumnDefinitions="Auto,*,Auto,Auto" Margin="9,0,7,3">
          <Grid Width="16" Height="16" VerticalAlignment="Center">
            <Path Name="TabIcon{index}" Classes="icon tiny" Data="{GLOBE}"/>
            <Path Name="TabSpinner{index}" Classes="icon spinner" Data="{SPINNER}" IsVisible="False"/>
          </Grid>
          <TextBlock Name="TabTitle{index}" Grid.Column="1" Margin="8,0,4,0" VerticalAlignment="Center"
                     FontSize="12" Foreground="#242424" TextTrimming="CharacterEllipsis" TextWrapping="NoWrap"/>
          <Button Name="TabAudio{index}" Grid.Column="2" Classes="chrome small" Margin="0,0,2,0" IsVisible="False">
            <Grid>
              <Path Name="TabSpeaker{index}" Classes="icon tiny" Data="{SPEAKER}" StrokeThickness="1"/>
              <Path Name="TabMuted{index}" Classes="icon tiny" Data="{SPEAKER_MUTED}" StrokeThickness="1"
                    IsVisible="False"/>
            </Grid>
          </Button>
          <Button Name="TabClose{index}" Grid.Column="3" Classes="chrome small">
            <Path Classes="icon tiny" Data="{CLOSE}" StrokeThickness="1"/>
          </Button>
          <Border Name="TabSeparator{index}" Grid.Column="3" Width="1" Height="20" Margin="0,0,-8,0"
                  HorizontalAlignment="Right" VerticalAlignment="Center" Background="#9A9A9A" IsVisible="False"/>
        </Grid>
      </Button>"##
    )
}

fn bar_xaml() -> String {
    let tabs: String = (0..TAB_SLOTS).map(tab_xaml).collect();
    format!(
        r##"<Window xmlns="https://github.com/avaloniaui" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#E3E3E3" FontFamily="$Default">
  {STYLES}
  <Grid RowDefinitions="{TAB_STRIP_HEIGHT},*">
    <Border Height="1" VerticalAlignment="Bottom" Background="#D1D1D1"/>
    <StackPanel Orientation="Horizontal" Margin="{LEFT_MARGIN},0,0,0">
      {tabs}
      <Button Name="NewTab" Classes="chrome strip" Width="28" Height="28" Margin="7,0,0,2"
              VerticalAlignment="Center">
        <Path Classes="icon" Data="{PLUS}" StrokeThickness="1.1"/>
      </Button>
    </StackPanel>
    <Border Grid.Row="1" Background="#FFFFFF" BorderBrush="#E0E0E0" BorderThickness="0,0,0,1">
      <Grid>
      <Border Name="Progress" Height="2" HorizontalAlignment="Left" VerticalAlignment="Bottom" Background="#0F6CBD"
              IsVisible="False"/>
      <DockPanel Margin="5,0,8,0">
        <Button Name="Back" Classes="chrome tool" DockPanel.Dock="Left">
          <Path Classes="icon" Data="{BACK}"/>
        </Button>
        <Button Name="Forward" Classes="chrome tool" DockPanel.Dock="Left">
          <Path Classes="icon" Data="{FORWARD}"/>
        </Button>
        <Button Name="Reload" Classes="chrome tool" DockPanel.Dock="Left">
          <Grid>
            <Path Name="ReloadIcon" Classes="icon" Data="{RELOAD}"/>
            <Path Name="StopIcon" Classes="icon" Data="{STOP}" IsVisible="False"/>
          </Grid>
        </Button>
        <Border Name="AddressBox" Classes="address" Height="32" CornerRadius="16"
                Margin="6,0,0,0" VerticalAlignment="Center" Cursor="Ibeam">
          <DockPanel Margin="10,0,14,0">
            <Button Name="SiteInfo" Classes="chrome small" DockPanel.Dock="Left" Margin="-2,0,6,0" Cursor="Arrow">
              <Grid Width="16">
                <Path Name="Lock" Classes="icon faint" Data="{LOCK}" StrokeThickness="1.1"/>
                <Path Name="Info" Classes="icon faint" Data="{INFO}" StrokeThickness="1.1" IsVisible="False"/>
              </Grid>
            </Button>
            <Button Name="Zoom" Classes="chrome badge" DockPanel.Dock="Right" Cursor="Arrow" IsVisible="False">
              <TextBlock Name="ZoomText" FontSize="12" Foreground="#424242" VerticalAlignment="Center"/>
            </Button>
            <TextBox Name="Address" Classes="address"/>
          </DockPanel>
        </Border>
      </DockPanel>
      </Grid>
    </Border>
  </Grid>
</Window>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(tabs: usize) -> Page {
        Page {
            tabs: (0..tabs)
                .map(|index| TabState {
                    title: format!("Tab {index}"),
                    loading: false,
                    active: index == 0,
                    ..TabState::default()
                })
                .collect(),
            can_add_tab: true,
            navigable: true,
            url: "https://example.com/".to_owned(),
            ..Page::default()
        }
    }

    #[test]
    fn a_press_on_the_address_focuses_it_with_everything_selected() {
        let mut toolbar = Toolbar::new(1280, 1.0).unwrap();
        toolbar.address_mut().show("https://example.com/");
        toolbar.show(&page(2));
        // oracle: the address field fills the toolbar row right of the three buttons.
        assert_eq!(toolbar.hit(640.0, 60.0), Hit::Address);
        assert!(toolbar.pointer_button(640.0, 60.0, true).is_empty());
        assert!(toolbar.pointer_button(640.0, 60.0, false).is_empty());
        assert!(toolbar.address().focused());
        assert_eq!(toolbar.address().selection(), (0, 20));
    }

    #[test]
    fn a_press_elsewhere_blurs_the_address_back_to_the_page() {
        let mut toolbar = Toolbar::new(1280, 1.0).unwrap();
        toolbar.show(&page(2));
        toolbar.address_mut().focus();
        toolbar.address_mut().type_text("typed");
        // mutant: keeping the typed text after a press on a tab fails here.
        let commands = toolbar.pointer_button(60.0, 20.0, true);
        assert_eq!(commands, [ToolbarCommand::Activate(0)]);
        assert!(!toolbar.address().focused());
        assert_eq!(toolbar.address().text(), "https://example.com/");
    }

    #[test]
    fn back_reports_its_click_on_release() {
        let mut toolbar = Toolbar::new(1280, 1.0).unwrap();
        toolbar.show(&page(1));
        // oracle: Back is the first 36-pixel button after the 5-pixel margin.
        assert!(toolbar.pointer_button(23.0, 60.0, true).is_empty());
        assert_eq!(toolbar.pointer_button(23.0, 60.0, false), [ToolbarCommand::Back]);
    }

    #[test]
    fn history_buttons_are_found_only_while_enabled() {
        let mut toolbar = Toolbar::new(640, 1.0).unwrap();
        let mut state = page(1);
        toolbar.show(&state);
        // oracle: Back is the first 36-pixel button after the 5-pixel margin, Forward the next.
        assert_eq!(toolbar.history_button(23.0, 60.0), Some(HistoryButton::Back));
        assert_eq!(toolbar.history_button(59.0, 60.0), Some(HistoryButton::Forward));
        assert_eq!(toolbar.history_button(300.0, 60.0), None, "the address field");
        // mutant: buttons without a tab to move offering a history.
        state.navigable = false;
        toolbar.show(&state);
        assert_eq!(toolbar.history_button(23.0, 60.0), None);
    }

    // oracle: Edge's address field shows the zoom as a badge at its right end while the page is not at 100%, and a
    // speaker on a tab that plays sound, crossed out when muted; both are buttons
    // mutant: the badge at 100%, or the sound button without a click
    #[test]
    fn zoom_badge_and_tab_sound_buttons_report_their_clicks() {
        let mut toolbar = Toolbar::new(1280, 1.0).unwrap();
        let mut state = page(2);
        toolbar.show(&state);
        assert_eq!(toolbar.hit(1260.0, 60.0), Hit::Address, "no badge at 100%");
        state.zoom_percent = 125;
        state.tabs[0].audio = TabAudio::Playing;
        toolbar.show(&state);
        assert_eq!(toolbar.hit(1250.0, 60.0), Hit::Button);
        assert!(toolbar.pointer_button(1250.0, 60.0, true).is_empty());
        assert_eq!(toolbar.pointer_button(1250.0, 60.0, false), [ToolbarCommand::ResetZoom]);
        assert!(!toolbar.address().focused(), "the badge is not the address field");
        // The server's answer takes the badge away; the address field stays as it was.
        state.zoom_percent = 100;
        toolbar.show(&state);
        assert!(!toolbar.address().focused());
        // The first tab is 240 wide from 8: close at its right end, the sound button left of it.
        let x = (8..248).rev().map(f64::from).find(|&x| {
            let mut commands = toolbar.pointer_button(x, 20.0, true);
            commands.extend(toolbar.pointer_button(x, 20.0, false));
            commands.contains(&ToolbarCommand::ToggleMute(0))
        });
        assert!(x.is_some(), "a sound button on the first tab");
        assert_eq!(toolbar.tab_at(300.0, 20.0), Some(1));
        assert_eq!(toolbar.tab_at(640.0, 60.0), None);
    }

    #[test]
    fn renders_only_what_changed() {
        let mut toolbar = Toolbar::new(640, 1.0).unwrap();
        toolbar.show(&page(1));
        let stride = 640 * 4;
        let mut frame = vec![0; stride * toolbar.height() as usize];
        assert!(!toolbar.render(&mut frame, stride).is_empty());
        assert!(toolbar.render(&mut frame, stride).is_empty());
        let mut next = page(1);
        next.tabs[0].title = "Renamed".to_owned();
        toolbar.show(&next);
        let changed = toolbar.render(&mut frame, stride);
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|rect| rect.y + rect.height <= 40), "{changed:?}");
    }
}
