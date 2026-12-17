//! What every chrome surface shares: the Fluent theme, the styles and icons of its markup, and helpers to update and
//! hit-test a surface's UI tree.

use std::cell::Cell;
use std::collections::HashSet;

use rustolonia_core::Value;
use rustolonia_core::offscreen::OffscreenView;
use rustolonia_core::props::{Prop, p};
use rustolonia_core::text;
use rustolonia_core::tree::{NodeId, with_ui};
use rustolonia_core::types::Kind;

/// What is under a point of a chrome surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// A button: a tab, its close button, new tab, back, forward, reload or a bottom bar button.
    Button,
    /// The address field.
    Address,
    /// Chrome with nothing to click.
    Background,
}

/// What is at (`x`, `y`) device pixels of `view`: `field` counts as the address field.
pub fn classify(view: &OffscreenView, x: f64, y: f64, field: Option<NodeId>) -> Hit {
    let Some(hit) = view.hit_test(x, y) else {
        return Hit::Background;
    };
    with_ui(|ui| {
        let mut node = Some(hit);
        while let Some(current) = node {
            if Some(current) == field {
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
pub fn install_theme() {
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if !INSTALLED.with(|installed| installed.replace(true)) {
        with_ui(rustolonia_theme_fluent::install);
    }
}

/// `length` device-independent pixels in device pixels at `scale`.
pub fn device_length(length: f64, scale: f64) -> u32 {
    // Clamped to a few thousand pixels, so the cast is exact.
    (length * scale).round().clamp(1.0, 4096.0) as u32
}

/// Sets `prop` of `node`, unless it already has that value, so that unchanged updates draw nothing.
pub fn set(ui: &mut rustolonia_core::Ui, node: NodeId, prop: Prop, value: Value) {
    if !ui.get(node, prop).same(&value) {
        ui.set(node, prop, value);
    }
}

/// Adds or removes `class` of `node`, unless it already has it or lacks it.
pub fn set_class(ui: &mut rustolonia_core::Ui, node: NodeId, class: &str, on: bool) {
    if ui.node(node).has_class(class) != on {
        if on {
            ui.add_class(node, class);
        } else {
            ui.remove_class(node, class);
        }
    }
}

// Icons are strokes in a 16-unit box, after the Fluent System Icons that Microsoft Edge draws.
pub const BACK: &str = "M14.5,8 H1.75 M6.75,3 L1.75,8 L6.75,13";
pub const FORWARD: &str = "M1.5,8 H14.25 M9.25,3 L14.25,8 L9.25,13";
pub const RELOAD: &str = "M13.5,8 A5.5,5.5 0 1 1 11.9,4.1 M12.5,1.25 V4.6 H9.15";
pub const STOP: &str = "M3,3 L13,13 M13,3 L3,13";
pub const PLUS: &str = "M8,1.5 V14.5 M1.5,8 H14.5";
pub const CLOSE: &str = "M3.25,3.25 L10.75,10.75 M10.75,3.25 L3.25,10.75";
pub const GLOBE: &str = "M8,1.5 A6.5,6.5 0 1 0 8,14.5 A6.5,6.5 0 1 0 8,1.5 M1.5,8 H14.5 M2.4,4.9 H13.6 M2.4,11.1 H13.6 \
                     M8,1.5 C5.6,3.8 5.6,12.2 8,14.5 M8,1.5 C10.4,3.8 10.4,12.2 8,14.5";
pub const SPINNER: &str = "M8,2 A6,6 0 1 1 2,8";
pub const LOCK: &str = "M5.25,6.5 V4.75 A2.75,2.75 0 0 1 10.75,4.75 V6.5 M4.75,6.5 H11.25 A1.5,1.5 0 0 1 12.75,8 V12.5 \
                    A1.5,1.5 0 0 1 11.25,14 H4.75 A1.5,1.5 0 0 1 3.25,12.5 V8 A1.5,1.5 0 0 1 4.75,6.5 Z M8,10 V10.5";
pub const INFO: &str = "M8,1.5 A6.5,6.5 0 1 0 8,14.5 A6.5,6.5 0 1 0 8,1.5 M8,7.25 V11.25 M8,4.75 V4.85";
pub const PRINTER: &str = "M4,6 V1.5 H12 V6 M4,12 H2.5 A1,1 0 0 1 1.5,11 V7 A1,1 0 0 1 2.5,6 H13.5 A1,1 0 0 1 14.5,7 \
                       V11 A1,1 0 0 1 13.5,12 H12 M4,9.5 H12 V14.5 H4 Z";
pub const DOWNLOAD: &str = "M8,1.5 V10.5 M4.25,6.75 L8,10.5 L11.75,6.75 M2.5,14 H13.5";
pub const UP: &str = "M8,14.25 V1.75 M3,6.75 L8,1.75 L13,6.75";
pub const CHEVRON_UP: &str = "M3.5,10 L8,5.5 L12.5,10";
pub const CHEVRON_DOWN: &str = "M3.5,6 L8,10.5 L12.5,6";
pub const UPLOAD: &str = "M8,10.5 V1.5 M4.25,5.25 L8,1.5 L11.75,5.25 M2.5,14 H13.5";
pub const FOLDER: &str = "M1.75,4.25 A1,1 0 0 1 2.75,3.25 H6.25 L7.75,4.75 H13.25 A1,1 0 0 1 14.25,5.75 V12 A1,1 0 0 1 \
                      13.25,13 H2.75 A1,1 0 0 1 1.75,12 Z";
pub const DOCUMENT: &str = "M3.75,1.75 H9.5 L12.25,4.5 V14.25 H3.75 Z M9.25,1.75 V4.75 H12.25";
pub const DRIVE: &str = "M1.75,6.25 H14.25 V12.25 H1.75 Z M1.75,6.25 L3.5,2.75 H12.5 L14.25,6.25 M11.25,9.25 V9.35";
pub const SPEAKER: &str = "M2,6 H4.5 L8,3 V13 L4.5,10 H2 Z M10.5,5.75 A3.25,3.25 0 0 1 10.5,10.25 \
                       M12.25,3.75 A6,6 0 0 1 12.25,12.25";
pub const SPEAKER_MUTED: &str = "M2,6 H4.5 L8,3 V13 L4.5,10 H2 Z M10.5,6 L14,10 M14,6 L10.5,10";
pub const KEY: &str = "M10.75,1.75 A3.5,3.5 0 1 1 10.75,8.75 A3.5,3.5 0 1 1 10.75,1.75 M8.3,7.7 L2,14 M3.75,12.25 L5.5,14 \
                   M5.5,10.5 L7,12 M11.5,4.25 V4.35";

// Microsoft Edge's light theme, measured from Edge 158 on Windows 11: a grey strip, a white active tab outlined
// like the toolbar it opens into, a white toolbar with square-rounded buttons and a pill address field with a thin
// outline.
pub const STYLES: &str = r##"
  <Window.Styles>
    <Style Selector="Button.chrome">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="Foreground" Value="#242424"/>
      <Setter Property="BorderBrush" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="CornerRadius" Value="4"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="Focusable" Value="False"/>
      <Setter Property="RenderTransform" Value="none"/>
      <Setter Property="HorizontalContentAlignment" Value="Center"/>
      <Setter Property="VerticalContentAlignment" Value="Center"/>
      <Setter Property="Template">
        <ControlTemplate>
          <Border Name="Bg" Background="{TemplateBinding Background}" CornerRadius="{TemplateBinding CornerRadius}"
                  BorderBrush="{TemplateBinding BorderBrush}" BorderThickness="{TemplateBinding BorderThickness}">
            <ContentPresenter Name="Presenter" Content="{TemplateBinding Content}"
                              Padding="{TemplateBinding Padding}"
                              HorizontalContentAlignment="{TemplateBinding HorizontalContentAlignment}"
                              VerticalContentAlignment="{TemplateBinding VerticalContentAlignment}"/>
          </Border>
        </ControlTemplate>
      </Setter>
    </Style>
    <Style Selector="Button.chrome:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#0F000000"/>
    </Style>
    <Style Selector="Button.chrome:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#1F000000"/>
    </Style>
    <Style Selector="Button.chrome:disabled">
      <Setter Property="Opacity" Value="0.36"/>
    </Style>
    <Style Selector="Button.tool">
      <Setter Property="Width" Value="36"/>
      <Setter Property="Height" Value="32"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.small">
      <Setter Property="Width" Value="20"/>
      <Setter Property="Height" Value="20"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.strip:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#99FFFFFF"/>
    </Style>
    <Style Selector="Button.strip:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#E6FFFFFF"/>
    </Style>
    <Style Selector="Button.tab">
      <Setter Property="ClickMode" Value="Press"/>
      <Setter Property="Height" Value="36"/>
      <Setter Property="CornerRadius" Value="8,8,0,0"/>
      <Setter Property="BorderThickness" Value="1,1,1,0"/>
      <Setter Property="VerticalAlignment" Value="Bottom"/>
      <Setter Property="HorizontalContentAlignment" Value="Stretch"/>
    </Style>
    <Style Selector="Button.tab:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#99FFFFFF"/>
    </Style>
    <Style Selector="Button.tab:pressed /template/ Border#Bg">
      <Setter Property="Background" Value="#CCFFFFFF"/>
    </Style>
    <Style Selector="Button.tab.active /template/ Border#Bg">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
    </Style>
    <Style Selector="Path.icon">
      <Setter Property="Width" Value="16"/>
      <Setter Property="Height" Value="16"/>
      <Setter Property="Stretch" Value="None"/>
      <Setter Property="Stroke" Value="#242424"/>
      <Setter Property="StrokeThickness" Value="1.25"/>
      <Setter Property="StrokeLineCap" Value="Round"/>
      <Setter Property="StrokeJoin" Value="Round"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="HorizontalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Path.tiny">
      <Setter Property="Width" Value="14"/>
      <Setter Property="Height" Value="14"/>
      <Setter Property="StrokeThickness" Value="1.1"/>
    </Style>
    <Style Selector="Path.faint">
      <Setter Property="Stroke" Value="#616161"/>
    </Style>
    <Style Selector="Path.danger">
      <Setter Property="Stroke" Value="#C50F1F"/>
    </Style>
    <Style Selector="Button.badge">
      <Setter Property="Height" Value="24"/>
      <Setter Property="Padding" Value="8,0"/>
      <Setter Property="CornerRadius" Value="12"/>
      <Setter Property="FontSize" Value="12"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
      <Setter Property="Margin" Value="4,0,-8,0"/>
    </Style>
    <Style Selector="Path.spinner">
      <Setter Property="Stroke" Value="#0F6CBD"/>
      <Setter Property="StrokeThickness" Value="2"/>
      <Setter Property="RenderTransformOrigin" Value="50%,50%"/>
    </Style>
    <Style Selector="Button.row">
      <Setter Property="Height" Value="28"/>
      <Setter Property="HorizontalAlignment" Value="Stretch"/>
      <Setter Property="Padding" Value="8,0"/>
      <Setter Property="HorizontalContentAlignment" Value="Stretch"/>
      <Setter Property="BorderThickness" Value="1"/>
    </Style>
    <Style Selector="Button.row.selected /template/ Border#Bg">
      <Setter Property="Background" Value="#CFE4FA"/>
    </Style>
    <Style Selector="Button.row.focused">
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
    </Style>
    <Style Selector="Button.row.dimmed">
      <Setter Property="Opacity" Value="0.55"/>
    </Style>
    <Style Selector="Button.outline">
      <Setter Property="Height" Value="28"/>
      <Setter Property="Padding" Value="12,0"/>
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
      <Setter Property="BorderThickness" Value="1"/>
      <Setter Property="FontSize" Value="12"/>
      <Setter Property="VerticalAlignment" Value="Center"/>
    </Style>
    <Style Selector="Button.primary">
      <Setter Property="Background" Value="#0F6CBD"/>
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
      <Setter Property="Foreground" Value="#FFFFFF"/>
    </Style>
    <Style Selector="Button.primary:pointerover /template/ Border#Bg">
      <Setter Property="Background" Value="#115EA3"/>
    </Style>
    <Style Selector="Border.address">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#D1D1D1"/>
      <Setter Property="BorderThickness" Value="1"/>
      <Setter Property="Padding" Value="1"/>
    </Style>
    <Style Selector="Border.address:pointerover">
      <Setter Property="Background" Value="#F5F5F5"/>
      <Setter Property="BorderBrush" Value="#C7C7C7"/>
    </Style>
    <Style Selector="Border.address:focus-within">
      <Setter Property="Background" Value="#FFFFFF"/>
      <Setter Property="BorderBrush" Value="#0F6CBD"/>
      <Setter Property="BorderThickness" Value="2"/>
      <Setter Property="Padding" Value="0"/>
    </Style>
    <Style Selector="Border.address.error:not(:focus-within)">
      <Setter Property="BorderBrush" Value="#C50F1F"/>
    </Style>
    <Style Selector="TextBox.address">
      <Setter Property="Background" Value="Transparent"/>
      <Setter Property="BorderThickness" Value="0"/>
      <Setter Property="MinHeight" Value="0"/>
      <Setter Property="MinWidth" Value="0"/>
      <Setter Property="Padding" Value="0"/>
      <Setter Property="FontSize" Value="14"/>
      <Setter Property="Foreground" Value="#242424"/>
      <Setter Property="CaretBrush" Value="#242424"/>
      <Setter Property="SelectionBrush" Value="#2169EB"/>
      <Setter Property="SelectionForegroundBrush" Value="#FFFFFF"/>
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
      <Setter Property="Foreground" Value="#242424"/>
    </Style>
    <Style Selector="Border.address.error TextBox.address">
      <Setter Property="Foreground" Value="#B10E1C"/>
    </Style>
  </Window.Styles>"##;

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
