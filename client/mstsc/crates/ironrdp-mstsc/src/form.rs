//! The state behind the connection dialog: one signal per setting, converted to and from a `Profile`.

use core::cell::{Cell, RefCell};

use ironrdp_propertyset::PropertySet;
use rustolonia::Signal;

use crate::profile::{
    AudioPlayback, ColorDepth, ConnectionType, Experience, GatewayUsage, KeyboardHook, Profile, ServerAuthentication,
};

/// Desktop sizes offered by the size slider, smallest first, before the screen size caps them.
const STANDARD_SIZES: [(i32, i32); 15] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1152, 864),
    (1280, 720),
    (1280, 768),
    (1280, 800),
    (1280, 1024),
    (1366, 768),
    (1400, 1050),
    (1440, 900),
    (1600, 1200),
    (1680, 1050),
    (1920, 1080),
    (1920, 1200),
];

/// Reads the computer name the dialog's box shows, or returns `None` while no box is shown.
type AddressReader = Box<dyn Fn() -> rustolonia::Result<Option<String>>>;

/// One signal per dialog setting.
///
/// Every field is a handle, so the dialog and the connect action share the same state.
pub(crate) struct Form {
    pub(crate) expanded: Signal<bool>,
    pub(crate) tab: Signal<i32>,
    /// The computer name a newly drawn box shows.
    /// INVARIANT: while a box is shown, the box holds the current name, because its edits do not reach this signal.
    pub(crate) address: Signal<String>,
    shown_address: RefCell<Option<AddressReader>>,
    pub(crate) user_name: Signal<String>,
    /// Desktop sizes the slider steps through; the position after the last one is the full screen.
    pub(crate) sizes: Signal<Vec<(i32, i32)>>,
    pub(crate) size_position: Signal<f64>,
    pub(crate) use_multimon: Signal<bool>,
    pub(crate) color_index: Signal<i32>,
    pub(crate) show_connection_bar: Signal<bool>,
    pub(crate) keyboard_index: Signal<i32>,
    pub(crate) audio_playback: Signal<AudioPlayback>,
    pub(crate) audio_capture: Signal<bool>,
    pub(crate) redirect_printers: Signal<bool>,
    pub(crate) redirect_clipboard: Signal<bool>,
    pub(crate) redirect_drives: Signal<bool>,
    pub(crate) redirect_smart_cards: Signal<bool>,
    pub(crate) redirect_ports: Signal<bool>,
    pub(crate) connection_index: Signal<i32>,
    pub(crate) wallpaper: Signal<bool>,
    pub(crate) font_smoothing: Signal<bool>,
    pub(crate) composition: Signal<bool>,
    pub(crate) full_window_drag: Signal<bool>,
    pub(crate) menu_animations: Signal<bool>,
    pub(crate) themes: Signal<bool>,
    pub(crate) persistent_cache: Signal<bool>,
    pub(crate) auto_reconnect: Signal<bool>,
    pub(crate) authentication_index: Signal<i32>,
    pub(crate) gateway_usage: Signal<bool>,
    /// The `gatewayusagemethod` the loaded settings use for no gateway, which saving keeps while the gateway stays off.
    gateway_off: Cell<i32>,
    pub(crate) gateway_host: Signal<String>,
    /// "Always ask for credentials", which the dialog offers when credentials are saved for the computer.
    pub(crate) always_prompt: Signal<bool>,
    /// "Allow me to save credentials", which offers to save the credentials typed for this run only and is never written to a file.
    pub(crate) allow_saving: Signal<bool>,
    /// The account of the credentials saved for the computer the dialog shows, if any.
    pub(crate) saved_account: Signal<Option<String>>,
    /// The connection type whose experience preset was last applied, so that reloading a selection does not overwrite custom flags.
    pub(crate) applied_connection: Cell<i32>,
    /// Settings the dialog has no control for, kept so that saving a loaded file does not drop them.
    pub(crate) unmodeled: RefCell<PropertySet>,
    pub(crate) screen: (i32, i32),
    /// Whether public mode keeps the bitmap cache off, whatever a file or the user asks for.
    pub(crate) public: bool,
}

impl Form {
    pub(crate) fn new(profile: &Profile, screen: (i32, i32), public: bool) -> Self {
        let form = Self {
            expanded: Signal::new(false),
            tab: Signal::new(0),
            address: Signal::new(String::new()),
            shown_address: RefCell::new(None),
            user_name: Signal::new(String::new()),
            sizes: Signal::new(Vec::new()),
            size_position: Signal::new(0.0),
            use_multimon: Signal::new(false),
            color_index: Signal::new(0),
            show_connection_bar: Signal::new(true),
            keyboard_index: Signal::new(2),
            audio_playback: Signal::new(AudioPlayback::Local),
            audio_capture: Signal::new(false),
            redirect_printers: Signal::new(true),
            redirect_clipboard: Signal::new(true),
            redirect_drives: Signal::new(false),
            redirect_smart_cards: Signal::new(false),
            redirect_ports: Signal::new(false),
            connection_index: Signal::new(0),
            wallpaper: Signal::new(false),
            font_smoothing: Signal::new(false),
            composition: Signal::new(false),
            full_window_drag: Signal::new(false),
            menu_animations: Signal::new(false),
            themes: Signal::new(false),
            persistent_cache: Signal::new(true),
            auto_reconnect: Signal::new(true),
            authentication_index: Signal::new(0),
            gateway_usage: Signal::new(false),
            gateway_off: Cell::new(0),
            gateway_host: Signal::new(String::new()),
            always_prompt: Signal::new(false),
            allow_saving: Signal::new(false),
            saved_account: Signal::new(None),
            applied_connection: Cell::new(0),
            unmodeled: RefCell::new(PropertySet::default()),
            screen,
            public,
        };
        form.load(profile);
        form
    }

    /// Replaces every setting with the profile's, except the expanded state and the selected tab.
    pub(crate) fn load(&self, profile: &Profile) {
        self.address.set(profile.address.clone());
        self.user_name.set(profile.user_name.clone());
        self.load_size(profile);
        self.use_multimon.set(profile.use_multimon);
        self.color_index.set(index_in(&ColorDepth::ALL, profile.color_depth));
        self.show_connection_bar.set(profile.show_connection_bar);
        self.keyboard_index.set(index_in(&KeyboardHook::ALL, profile.keyboard));
        self.audio_playback.set(profile.audio_playback);
        self.audio_capture.set(profile.audio_capture);
        self.redirect_printers.set(profile.redirect_printers);
        self.redirect_clipboard.set(profile.redirect_clipboard);
        self.redirect_drives.set(profile.redirect_drives);
        self.redirect_smart_cards.set(profile.redirect_smart_cards);
        self.redirect_ports.set(profile.redirect_ports);
        let connection = index_in(&ConnectionType::ALL, profile.connection_type);
        self.applied_connection.set(connection);
        self.connection_index.set(connection);
        self.wallpaper.set(profile.experience.wallpaper);
        self.font_smoothing.set(profile.experience.font_smoothing);
        self.composition.set(profile.experience.composition);
        self.full_window_drag.set(profile.experience.full_window_drag);
        self.menu_animations.set(profile.experience.menu_animations);
        self.themes.set(profile.experience.themes);
        self.persistent_cache.set(profile.persistent_cache && !self.public);
        self.auto_reconnect.set(profile.auto_reconnect);
        self.authentication_index.set(match profile.server_authentication {
            ServerAuthentication::ConnectSilently => 0,
            ServerAuthentication::Warn => 1,
            ServerAuthentication::Refuse => 2,
        });
        self.gateway_usage.set(profile.gateway_usage == GatewayUsage::Always);
        self.gateway_off.set(match profile.gateway_usage {
            GatewayUsage::Never(value) => value,
            GatewayUsage::Always => 0,
        });
        self.gateway_host.set(profile.gateway_host.clone());
        self.always_prompt.set(profile.always_prompt);
        *self.unmodeled.borrow_mut() = profile.unmodeled.clone();
    }

    fn load_size(&self, profile: &Profile) {
        let mut sizes: Vec<(i32, i32)> = STANDARD_SIZES
            .into_iter()
            .filter(|&(width, height)| width <= self.screen.0 && height <= self.screen.1)
            .collect();
        let wanted = (profile.desktop_width, profile.desktop_height);
        let position = if profile.full_screen {
            sizes.len()
        } else {
            match sizes.iter().position(|&size| size == wanted) {
                Some(position) => position,
                None => {
                    let area = |(width, height): (i32, i32)| i64::from(width) * i64::from(height);
                    let position = sizes.partition_point(|&size| area(size) < area(wanted));
                    sizes.insert(position, wanted);
                    position
                }
            }
        };
        self.sizes.set(sizes);
        self.size_position.set(slider_value(position));
    }

    /// The text under the size slider.
    pub(crate) fn size_label(&self) -> String {
        let position = slider_position(self.size_position.get());
        self.sizes.with(|sizes| match sizes.get(position) {
            Some(&(width, height)) => format!("{width} by {height} pixels"),
            None => "Full Screen".to_owned(),
        })
    }

    /// Applies the experience preset of the selected connection type, unless it is already applied or is automatic.
    pub(crate) fn apply_connection_preset(&self) {
        let index = self.connection_index.get_untracked();
        if self.applied_connection.replace(index) == index {
            return;
        }
        let Some(&kind) = usize::try_from(index)
            .ok()
            .and_then(|index| ConnectionType::ALL.get(index))
        else {
            return;
        };
        if kind == ConnectionType::Detect {
            return;
        }
        let preset = Experience::preset(kind);
        self.wallpaper.set(preset.wallpaper);
        self.font_smoothing.set(preset.font_smoothing);
        self.composition.set(preset.composition);
        self.full_window_drag.set(preset.full_window_drag);
        self.menu_animations.set(preset.menu_animations);
        self.themes.set(preset.themes);
    }

    /// Makes the form take the computer name from `read`, which returns what the dialog's box shows, or `None` while no box is shown.
    pub(crate) fn read_address_from(&self, read: impl Fn() -> rustolonia::Result<Option<String>> + 'static) {
        *self.shown_address.borrow_mut() = Some(Box::new(read));
    }

    /// Copies the computer name the box shows into `address`, so that a box drawn in its place shows the same name.
    pub(crate) fn commit_address(&self) -> rustolonia::Result<()> {
        self.address.set_if_changed(self.current_address()?);
        Ok(())
    }

    /// The computer name the box shows, or the last one committed while no box is shown.
    pub(crate) fn current_address(&self) -> rustolonia::Result<String> {
        Ok(self
            .shown_address
            .borrow()
            .as_ref()
            .map(|read| read())
            .transpose()?
            .flatten()
            .unwrap_or_else(|| self.address.get_untracked()))
    }

    /// The settings to connect with: the dialog's, after what public mode overrides.
    pub(crate) fn connection_profile(&self) -> rustolonia::Result<Profile> {
        let mut profile = self.to_profile()?;
        if self.public {
            profile.restrict_for_public_mode();
        }
        Ok(profile)
    }

    pub(crate) fn to_profile(&self) -> rustolonia::Result<Profile> {
        let position = slider_position(self.size_position.get_untracked());
        let (full_screen, size) = self.sizes.with_untracked(|sizes| match sizes.get(position) {
            Some(&size) => (false, size),
            None => (true, self.screen),
        });
        let default = Profile::default();
        Ok(Profile {
            address: self.current_address()?.trim().to_owned(),
            user_name: self.user_name.get_untracked().trim().to_owned(),
            full_screen,
            desktop_width: size.0,
            desktop_height: size.1,
            use_multimon: self.use_multimon.get_untracked(),
            color_depth: pick(&ColorDepth::ALL, self.color_index.get_untracked(), default.color_depth),
            show_connection_bar: self.show_connection_bar.get_untracked(),
            keyboard: pick(
                &KeyboardHook::ALL,
                self.keyboard_index.get_untracked(),
                default.keyboard,
            ),
            audio_playback: self.audio_playback.get_untracked(),
            audio_capture: self.audio_capture.get_untracked(),
            redirect_printers: self.redirect_printers.get_untracked(),
            redirect_clipboard: self.redirect_clipboard.get_untracked(),
            redirect_drives: self.redirect_drives.get_untracked(),
            redirect_smart_cards: self.redirect_smart_cards.get_untracked(),
            redirect_ports: self.redirect_ports.get_untracked(),
            connection_type: pick(
                &ConnectionType::ALL,
                self.connection_index.get_untracked(),
                default.connection_type,
            ),
            experience: Experience {
                wallpaper: self.wallpaper.get_untracked(),
                font_smoothing: self.font_smoothing.get_untracked(),
                composition: self.composition.get_untracked(),
                full_window_drag: self.full_window_drag.get_untracked(),
                menu_animations: self.menu_animations.get_untracked(),
                themes: self.themes.get_untracked(),
            },
            persistent_cache: self.persistent_cache.get_untracked(),
            auto_reconnect: self.auto_reconnect.get_untracked(),
            server_authentication: match self.authentication_index.get_untracked() {
                0 => ServerAuthentication::ConnectSilently,
                2 => ServerAuthentication::Refuse,
                _ => ServerAuthentication::Warn,
            },
            gateway_usage: if self.gateway_usage.get_untracked() {
                GatewayUsage::Always
            } else {
                GatewayUsage::Never(self.gateway_off.get())
            },
            gateway_host: self.gateway_host.get_untracked().trim().to_owned(),
            always_prompt: self.always_prompt.get_untracked(),
            unmodeled: self.unmodeled.borrow().clone(),
        })
    }
}

fn index_in<T: PartialEq + Copy>(all: &[T], value: T) -> i32 {
    all.iter()
        .position(|&candidate| candidate == value)
        .and_then(|position| i32::try_from(position).ok())
        .unwrap_or_default()
}

fn pick<T: Copy>(all: &[T], index: i32, fallback: T) -> T {
    usize::try_from(index)
        .ok()
        .and_then(|index| all.get(index).copied())
        .unwrap_or(fallback)
}

fn slider_value(position: usize) -> f64 {
    f64::from(u32::try_from(position).unwrap_or(u32::MAX))
}

/// The slider position nearest to `value`; the slider never leaves 0 to a few dozen steps.
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to a range that fits a usize"
)]
fn slider_position(value: f64) -> usize {
    value.round().clamp(0.0, 1024.0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_mode_keeps_the_bitmap_cache_off_after_a_file_is_opened_or_the_box_is_edited() {
        let cached = Profile {
            persistent_cache: true,
            ..Profile::default()
        };
        let public = Form::new(&Profile::default(), (1920, 1080), true);
        public.load(&cached);
        assert!(!public.persistent_cache.get_untracked());
        assert!(!public.connection_profile().expect("readable form").persistent_cache);

        public.persistent_cache.set(true);
        assert!(public.to_profile().expect("readable form").persistent_cache);
        assert!(!public.connection_profile().expect("readable form").persistent_cache);

        let ordinary = Form::new(&Profile::default(), (1920, 1080), false);
        ordinary.load(&cached);
        assert!(ordinary.connection_profile().expect("readable form").persistent_cache);
    }

    #[test]
    fn connect_uses_the_computer_the_box_shows_when_the_box_reported_no_edit() {
        // oracle: the reported defect, where the dialog showed a computer name and Connect still found none.
        let form = Form::new(&Profile::default(), (1920, 1080), false);
        form.read_address_from(|| Ok(Some("test-host.local".to_owned())));
        assert_eq!(
            form.connection_profile().expect("readable form").address,
            "test-host.local"
        );
    }

    #[test]
    fn a_view_change_keeps_the_computer_the_box_shows() {
        // oracle: the reported defect; Show Options and the tabs draw a new box from `address`, which must not lose an edit.
        let form = Form::new(&Profile::default(), (1920, 1080), false);
        form.read_address_from(|| Ok(Some("test-host.local".to_owned())));
        form.commit_address().expect("readable form");
        assert_eq!(form.address.get_untracked(), "test-host.local");
    }

    #[test]
    fn without_a_box_the_form_keeps_its_computer() {
        // oracle: a tab without the Computer box, or a /v connection before the dialog is drawn, still has a computer to connect to.
        let profile = Profile {
            address: "test-host.local".to_owned(),
            ..Profile::default()
        };
        let form = Form::new(&profile, (1920, 1080), false);
        form.read_address_from(|| Ok(None));
        form.commit_address().expect("no mounted box");
        assert_eq!(
            form.connection_profile().expect("no mounted box").address,
            "test-host.local"
        );
    }

    #[test]
    fn a_failed_computer_read_never_uses_the_previous_destination() {
        // oracle: a visible box that cannot be read must block Connect, Save and view changes, not accept a stale destination.
        let profile = Profile {
            address: "previous-host.local".to_owned(),
            ..Profile::default()
        };
        let form = Form::new(&profile, (1920, 1080), false);
        form.read_address_from(|| Err(rustolonia::Error::NoUiContext));

        assert!(matches!(form.connection_profile(), Err(rustolonia::Error::NoUiContext)));
        assert!(matches!(form.to_profile(), Err(rustolonia::Error::NoUiContext)));
        assert!(matches!(form.commit_address(), Err(rustolonia::Error::NoUiContext)));
        assert_eq!(form.address.get_untracked(), "previous-host.local");
    }

    #[test]
    fn saving_keeps_the_stock_default_gateway_mode_while_the_gateway_stays_off() {
        // oracle: stock mstsc's Default.rdp holds gatewayusagemethod:i:4, which the clone now rewrites in place.
        let mut properties = PropertySet::new();
        properties.insert("gatewayusagemethod", 4);
        let form = Form::new(&Profile::from_properties(&properties), (1920, 1080), false);
        let saved = form.to_profile().expect("readable form").to_properties();
        assert_eq!(saved.get::<i32>("gatewayusagemethod"), Some(4));

        form.gateway_usage.set(true);
        let saved = form.to_profile().expect("readable form").to_properties();
        assert_eq!(saved.get::<i32>("gatewayusagemethod"), Some(1));
    }
}
