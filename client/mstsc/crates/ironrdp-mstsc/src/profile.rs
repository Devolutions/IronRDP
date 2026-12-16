//! The connection profile: every setting the connection dialog edits, its `.rdp` file keys, and the defaults of a new profile.

use ironrdp_propertyset::PropertySet;

pub(crate) const MIN_DESKTOP_SIZE: i32 = 200;
pub(crate) const MAX_DESKTOP_SIZE: i32 = 8192;
const DEFAULT_DESKTOP_WIDTH: i32 = 1024;
const DEFAULT_DESKTOP_HEIGHT: i32 = 768;

/// `PerformanceFlags` bits: the first four disable a feature, the last two enable one.
const PERF_DISABLE_WALLPAPER: u32 = 0x1;
const PERF_DISABLE_FULL_WINDOW_DRAG: u32 = 0x2;
const PERF_DISABLE_MENU_ANIMATIONS: u32 = 0x4;
const PERF_DISABLE_THEMES: u32 = 0x8;
const PERF_ENABLE_FONT_SMOOTHING: u32 = 0x80;
const PERF_ENABLE_DESKTOP_COMPOSITION: u32 = 0x100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorDepth {
    Bits32,
    Bits24,
    Bits16,
    Bits15,
    Bits8,
}

impl ColorDepth {
    pub(crate) const ALL: [Self; 5] = [Self::Bits32, Self::Bits24, Self::Bits16, Self::Bits15, Self::Bits8];

    pub(crate) fn from_bits(bits: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|depth| depth.bits() == bits)
    }

    pub(crate) fn bits(self) -> i32 {
        match self {
            Self::Bits32 => 32,
            Self::Bits24 => 24,
            Self::Bits16 => 16,
            Self::Bits15 => 15,
            Self::Bits8 => 8,
        }
    }

    /// The depth the control is asked for, which accepts only 16 and 32.
    pub(crate) fn control_bits(self) -> i32 {
        match self {
            Self::Bits32 | Self::Bits24 => 32,
            Self::Bits16 | Self::Bits15 | Self::Bits8 => 16,
        }
    }
}

/// Where Windows key combinations such as Alt+Tab go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardHook {
    Local,
    Remote,
    FullScreenOnly,
}

impl KeyboardHook {
    pub(crate) const ALL: [Self; 3] = [Self::Local, Self::Remote, Self::FullScreenOnly];

    pub(crate) fn from_value(value: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|hook| hook.value() == value)
    }

    pub(crate) fn value(self) -> i32 {
        match self {
            Self::Local => 0,
            Self::Remote => 1,
            Self::FullScreenOnly => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioPlayback {
    Local,
    /// Playing on the remote computer behaves like playing nothing in the control.
    Remote,
    Off,
}

impl AudioPlayback {
    pub(crate) fn from_value(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Local),
            1 => Some(Self::Remote),
            2 => Some(Self::Off),
            _ => None,
        }
    }

    pub(crate) fn value(self) -> i32 {
        match self {
            Self::Local => 0,
            Self::Remote => 1,
            Self::Off => 2,
        }
    }
}

/// The values of `connection type`, which select the experience defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionType {
    Modem,
    LowSpeedBroadband,
    Satellite,
    HighSpeedBroadband,
    Wan,
    Lan,
    Detect,
}

impl ConnectionType {
    pub(crate) const ALL: [Self; 7] = [
        Self::Modem,
        Self::LowSpeedBroadband,
        Self::Satellite,
        Self::HighSpeedBroadband,
        Self::Wan,
        Self::Lan,
        Self::Detect,
    ];

    pub(crate) fn from_value(value: i32) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.value() == value)
    }

    pub(crate) fn value(self) -> i32 {
        match self {
            Self::Modem => 1,
            Self::LowSpeedBroadband => 2,
            Self::Satellite => 3,
            Self::HighSpeedBroadband => 4,
            Self::Wan => 5,
            Self::Lan => 6,
            Self::Detect => 7,
        }
    }
}

/// The six visual features the Experience tab toggles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Experience {
    pub(crate) wallpaper: bool,
    pub(crate) font_smoothing: bool,
    pub(crate) composition: bool,
    pub(crate) full_window_drag: bool,
    pub(crate) menu_animations: bool,
    pub(crate) themes: bool,
}

impl Experience {
    /// The options a connection speed selects when it is chosen in the dialog.
    pub(crate) fn preset(kind: ConnectionType) -> Self {
        let rich = Self {
            wallpaper: true,
            font_smoothing: true,
            composition: true,
            full_window_drag: true,
            menu_animations: true,
            themes: true,
        };
        let plain = Self {
            wallpaper: false,
            font_smoothing: false,
            composition: false,
            full_window_drag: false,
            menu_animations: false,
            themes: false,
        };
        match kind {
            ConnectionType::Modem => plain,
            ConnectionType::LowSpeedBroadband => Self { themes: true, ..plain },
            ConnectionType::Satellite | ConnectionType::HighSpeedBroadband => Self {
                themes: true,
                composition: true,
                ..plain
            },
            ConnectionType::Wan | ConnectionType::Lan | ConnectionType::Detect => rich,
        }
    }

    pub(crate) fn performance_flags(self) -> u32 {
        let mut flags = 0;
        for (enabled, bit) in [
            (!self.wallpaper, PERF_DISABLE_WALLPAPER),
            (!self.full_window_drag, PERF_DISABLE_FULL_WINDOW_DRAG),
            (!self.menu_animations, PERF_DISABLE_MENU_ANIMATIONS),
            (!self.themes, PERF_DISABLE_THEMES),
            (self.font_smoothing, PERF_ENABLE_FONT_SMOOTHING),
            (self.composition, PERF_ENABLE_DESKTOP_COMPOSITION),
        ] {
            if enabled {
                flags |= bit;
            }
        }
        flags
    }
}

/// What to do when the server cannot prove its identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerAuthentication {
    ConnectSilently,
    Warn,
    Refuse,
}

impl ServerAuthentication {
    pub(crate) fn from_level(level: i32) -> Option<Self> {
        match level {
            0 => Some(Self::ConnectSilently),
            1 => Some(Self::Refuse),
            2 => Some(Self::Warn),
            _ => None,
        }
    }

    pub(crate) fn level(self) -> i32 {
        match self {
            Self::ConnectSilently => 0,
            Self::Refuse => 1,
            Self::Warn => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GatewayUsage {
    /// Never use a gateway.
    ///
    /// Holds the file's `gatewayusagemethod`, which is 0 or a mode the client does not support, such as stock `Default.rdp`'s 4, so saving writes it back unchanged.
    Never(i32),
    /// Always use the gateway named in the profile.
    Always,
}

impl GatewayUsage {
    fn from_value(value: i32) -> Self {
        // 1 always uses the gateway; every other value, including the unsupported automatic modes, uses none.
        if value == 1 { Self::Always } else { Self::Never(value) }
    }

    pub(crate) fn value(self) -> i32 {
        match self {
            Self::Never(value) => value,
            Self::Always => 1,
        }
    }
}

/// Every setting of one connection.
///
/// Keys that the dialog does not edit are kept in `unmodeled`, so opening and saving a file keeps them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Profile {
    pub(crate) address: String,
    pub(crate) user_name: String,
    pub(crate) full_screen: bool,
    pub(crate) desktop_width: i32,
    pub(crate) desktop_height: i32,
    pub(crate) use_multimon: bool,
    pub(crate) color_depth: ColorDepth,
    pub(crate) show_connection_bar: bool,
    pub(crate) keyboard: KeyboardHook,
    pub(crate) audio_playback: AudioPlayback,
    pub(crate) audio_capture: bool,
    pub(crate) redirect_printers: bool,
    pub(crate) redirect_clipboard: bool,
    pub(crate) redirect_drives: bool,
    pub(crate) redirect_smart_cards: bool,
    pub(crate) redirect_ports: bool,
    pub(crate) connection_type: ConnectionType,
    pub(crate) experience: Experience,
    pub(crate) persistent_cache: bool,
    pub(crate) auto_reconnect: bool,
    pub(crate) server_authentication: ServerAuthentication,
    pub(crate) gateway_usage: GatewayUsage,
    pub(crate) gateway_host: String,
    /// Whether to ask for credentials even when some are saved, which the dialog calls "Always ask for credentials".
    pub(crate) always_prompt: bool,
    pub(crate) unmodeled: PropertySet,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            address: String::new(),
            user_name: String::new(),
            full_screen: true,
            desktop_width: DEFAULT_DESKTOP_WIDTH,
            desktop_height: DEFAULT_DESKTOP_HEIGHT,
            use_multimon: false,
            color_depth: ColorDepth::Bits32,
            show_connection_bar: true,
            keyboard: KeyboardHook::FullScreenOnly,
            audio_playback: AudioPlayback::Local,
            audio_capture: false,
            redirect_printers: true,
            redirect_clipboard: true,
            redirect_drives: false,
            redirect_smart_cards: false,
            redirect_ports: false,
            connection_type: ConnectionType::Lan,
            experience: Experience {
                wallpaper: true,
                font_smoothing: true,
                composition: false,
                full_window_drag: false,
                menu_animations: false,
                themes: true,
            },
            persistent_cache: true,
            auto_reconnect: true,
            server_authentication: ServerAuthentication::Warn,
            gateway_usage: GatewayUsage::Never(0),
            gateway_host: String::new(),
            always_prompt: false,
            unmodeled: PropertySet::new(),
        }
    }
}

impl Profile {
    /// Reads a profile from parsed `.rdp` properties, falling back to the default for every missing or unrecognised value.
    pub(crate) fn from_properties(properties: &PropertySet) -> Self {
        let default = Self::default();
        let flag = |key: &str, fallback: bool| properties.get::<bool>(key).unwrap_or(fallback);
        let number = |key: &str| properties.get::<i32>(key);
        let text = |key: &str| properties.get::<&str>(key).map(str::to_owned);

        let experience = Experience {
            wallpaper: !flag("disable wallpaper", !default.experience.wallpaper),
            full_window_drag: !flag("disable full window drag", !default.experience.full_window_drag),
            menu_animations: !flag("disable menu anims", !default.experience.menu_animations),
            themes: !flag("disable themes", !default.experience.themes),
            font_smoothing: flag("allow font smoothing", default.experience.font_smoothing),
            composition: flag("allow desktop composition", default.experience.composition),
        };
        let connection_type = if flag("networkautodetect", false) {
            ConnectionType::Detect
        } else {
            number("connection type")
                .and_then(ConnectionType::from_value)
                .unwrap_or(default.connection_type)
        };

        let mut unmodeled = properties.clone();
        for key in MODELED_KEYS {
            unmodeled.remove(key);
        }
        // Only "all drives" is modelled; any other selection is kept as written and shares no drive.
        let drives = text("drivestoredirect").unwrap_or_default();
        let redirect_drives = drives.trim() == "*";
        if !redirect_drives && !drives.trim().is_empty() {
            unmodeled.insert("drivestoredirect", drives);
        }

        Self {
            address: text("full address").unwrap_or_default(),
            user_name: text("username").unwrap_or_default(),
            full_screen: number("screen mode id").map_or(default.full_screen, |mode| mode == 2),
            desktop_width: number("desktopwidth")
                .filter(|width| (MIN_DESKTOP_SIZE..=MAX_DESKTOP_SIZE).contains(width))
                .unwrap_or(default.desktop_width),
            desktop_height: number("desktopheight")
                .filter(|height| (MIN_DESKTOP_SIZE..=MAX_DESKTOP_SIZE).contains(height))
                .unwrap_or(default.desktop_height),
            use_multimon: flag("use multimon", default.use_multimon),
            color_depth: number("session bpp")
                .and_then(ColorDepth::from_bits)
                .unwrap_or(default.color_depth),
            show_connection_bar: flag("displayconnectionbar", default.show_connection_bar),
            keyboard: number("keyboardhook")
                .and_then(KeyboardHook::from_value)
                .unwrap_or(default.keyboard),
            audio_playback: number("audiomode")
                .and_then(AudioPlayback::from_value)
                .unwrap_or(default.audio_playback),
            audio_capture: flag("audiocapturemode", default.audio_capture),
            redirect_printers: flag("redirectprinters", default.redirect_printers),
            redirect_clipboard: flag("redirectclipboard", default.redirect_clipboard),
            redirect_drives,
            redirect_smart_cards: flag("redirectsmartcards", default.redirect_smart_cards),
            redirect_ports: flag("redirectcomports", default.redirect_ports),
            connection_type,
            experience,
            persistent_cache: flag("bitmapcachepersistenable", default.persistent_cache),
            auto_reconnect: flag("autoreconnection enabled", default.auto_reconnect),
            server_authentication: number("authentication level")
                .and_then(ServerAuthentication::from_level)
                .unwrap_or(default.server_authentication),
            gateway_usage: number("gatewayusagemethod").map_or(default.gateway_usage, GatewayUsage::from_value),
            gateway_host: text("gatewayhostname").unwrap_or_default(),
            always_prompt: flag("prompt for credentials", default.always_prompt),
            unmodeled,
        }
    }

    /// Writes the profile as `.rdp` properties, on top of the keys it did not model.
    pub(crate) fn to_properties(&self) -> PropertySet {
        let mut properties = self.unmodeled.clone();
        properties.insert("full address", self.address.as_str());
        properties.insert("username", self.user_name.as_str());
        properties.insert("screen mode id", if self.full_screen { 2 } else { 1 });
        properties.insert("desktopwidth", self.desktop_width);
        properties.insert("desktopheight", self.desktop_height);
        properties.insert("use multimon", self.use_multimon);
        properties.insert("session bpp", self.color_depth.bits());
        properties.insert("displayconnectionbar", self.show_connection_bar);
        properties.insert("keyboardhook", self.keyboard.value());
        properties.insert("audiomode", self.audio_playback.value());
        properties.insert("audiocapturemode", self.audio_capture);
        properties.insert("redirectprinters", self.redirect_printers);
        properties.insert("redirectclipboard", self.redirect_clipboard);
        properties.insert("redirectsmartcards", self.redirect_smart_cards);
        properties.insert("redirectcomports", self.redirect_ports);
        // Turning drive sharing on selects all drives; otherwise a selection kept from the file is written back unchanged.
        if self.redirect_drives {
            properties.insert("drivestoredirect", "*");
        } else if self.unmodeled.get::<&str>("drivestoredirect").is_none() {
            properties.insert("drivestoredirect", "");
        }
        properties.insert("connection type", self.connection_type.value());
        properties.insert("networkautodetect", self.connection_type == ConnectionType::Detect);
        properties.insert("disable wallpaper", !self.experience.wallpaper);
        properties.insert("disable full window drag", !self.experience.full_window_drag);
        properties.insert("disable menu anims", !self.experience.menu_animations);
        properties.insert("disable themes", !self.experience.themes);
        properties.insert("allow font smoothing", self.experience.font_smoothing);
        properties.insert("allow desktop composition", self.experience.composition);
        properties.insert("bitmapcachepersistenable", self.persistent_cache);
        properties.insert("autoreconnection enabled", self.auto_reconnect);
        properties.insert("authentication level", self.server_authentication.level());
        properties.insert("gatewayusagemethod", self.gateway_usage.value());
        properties.insert("gatewayhostname", self.gateway_host.as_str());
        properties.insert("prompt for credentials", self.always_prompt);
        properties
    }

    /// The `.rdp` keys the control cannot honour, with what the file asks for, so the shell can say what it ignores.
    pub(crate) fn unsupported_requests(&self) -> Vec<&'static str> {
        let wants = |key: &str| {
            self.unmodeled.get::<i32>(key).is_some_and(|value| value != 0)
                || self
                    .unmodeled
                    .get::<&str>(key)
                    .is_some_and(|value| !value.trim().is_empty())
        };
        let mut found = Vec::new();
        for (key, label) in UNSUPPORTED_FLAGS {
            if wants(key) {
                found.push(*label);
            }
        }
        if !self.redirect_drives && wants("drivestoredirect") {
            found.push("sharing only some local drives");
        }
        if self.audio_playback == AudioPlayback::Remote {
            found.push("playing audio on the remote computer");
        }
        if matches!(self.gateway_usage, GatewayUsage::Never(2 | 3)) {
            found.push("automatic or default RD Gateway selection");
        }
        found
    }

    /// Applies what public mode overrides, whatever a file or the dialog asked for.
    pub(crate) fn restrict_for_public_mode(&mut self) {
        self.persistent_cache = false;
    }

    /// Whether the remote desktop follows the window size, which the `.rdp` key `dynamic resolution` turns off with 0.
    ///
    /// The dialog does not edit the key, so it stays among the unmodelled keys and a file keeps it.
    pub(crate) fn dynamic_resolution(&self) -> bool {
        self.unmodeled.get::<i32>("dynamic resolution") != Some(0)
    }

    /// Whether the remote desktop is scaled to the window, which the `.rdp` key `smart sizing` turns on with a value other than 0.
    ///
    /// The dialog does not edit the key, so it stays among the unmodelled keys and a file keeps it.
    pub(crate) fn smart_sizing(&self) -> bool {
        self.unmodeled
            .get::<i32>("smart sizing")
            .is_some_and(|value| value != 0)
    }

    /// The desktop size to request in a window of `width` by `height` pixels, kept inside the limits the protocol allows.
    pub(crate) fn desktop_size_for(width: i32, height: i32) -> (i32, i32) {
        (
            width.clamp(MIN_DESKTOP_SIZE, MAX_DESKTOP_SIZE) & !3,
            height.clamp(MIN_DESKTOP_SIZE, MAX_DESKTOP_SIZE) & !1,
        )
    }
}

/// Accepts a host name or an address, optionally followed by a port, and nothing a server name cannot contain.
pub(crate) fn is_valid_server_name(name: &str) -> bool {
    const MAX_LENGTH: usize = 256;
    if name.len() > MAX_LENGTH {
        return false;
    }
    let host = match name.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            if port.parse::<u16>().is_err() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return false;
            }
            host
        }
        _ => name,
    };
    if let Some(literal) = host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        return literal.parse::<core::net::Ipv6Addr>().is_ok();
    }
    if name.starts_with('[') {
        return name.parse::<core::net::SocketAddrV6>().is_ok();
    }
    !host.is_empty()
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

/// Splits a name accepted by [`is_valid_server_name`] into the host and the port it carries, if any.
///
/// An IPv6 literal comes back without its brackets, which is how both controls take it in `Server`.
pub(crate) fn split_server_address(name: &str) -> (String, Option<u16>) {
    let name = name.trim();
    if name.starts_with('[') {
        if let Ok(address) = name.parse::<core::net::SocketAddrV6>() {
            return (address.ip().to_string(), Some(address.port()));
        }
        let literal = name.trim_start_matches('[').trim_end_matches(']');
        return (literal.to_owned(), None);
    }
    match name.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse::<u16>() {
            Ok(port) => (host.to_owned(), Some(port)),
            Err(_) => (name.to_owned(), None),
        },
        _ => (name.to_owned(), None),
    }
}

/// `.rdp` features that are neither modelled nor available through the control.
const UNSUPPORTED_FLAGS: &[(&str, &str)] = &[
    ("remoteapplicationmode", "RemoteApp launching"),
    ("restrictedadmin", "restricted administration mode"),
    ("remoteguard", "Remote Credential Guard"),
    ("redirectposdevices", "point-of-service device redirection"),
    ("devicestoredirect", "plug-and-play device redirection"),
    ("usbdevicestoredirect", "USB device redirection"),
    ("use redirection server name", "redirection server names"),
    ("enablerdsaadauth", "Microsoft Entra authentication"),
    ("negotiate security layer", "standard RDP security"),
];

/// The `.rdp` keys the profile reads and writes.
const MODELED_KEYS: &[&str] = &[
    "full address",
    "username",
    "screen mode id",
    "desktopwidth",
    "desktopheight",
    "use multimon",
    "session bpp",
    "displayconnectionbar",
    "keyboardhook",
    "audiomode",
    "audiocapturemode",
    "redirectprinters",
    "redirectclipboard",
    "redirectsmartcards",
    "redirectcomports",
    "drivestoredirect",
    "connection type",
    "networkautodetect",
    "disable wallpaper",
    "disable full window drag",
    "disable menu anims",
    "disable themes",
    "allow font smoothing",
    "allow desktop composition",
    "bitmapcachepersistenable",
    "autoreconnection enabled",
    "authentication level",
    "gatewayusagemethod",
    "gatewayhostname",
    "prompt for credentials",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn customised() -> Profile {
        let mut unmodeled = PropertySet::new();
        unmodeled.insert("winposstr", "0,3,0,0,800,600");
        Profile {
            address: "host.example:3390".to_owned(),
            user_name: "CONTOSO\\alice".to_owned(),
            full_screen: true,
            desktop_width: 1280,
            desktop_height: 720,
            use_multimon: true,
            color_depth: ColorDepth::Bits15,
            show_connection_bar: false,
            keyboard: KeyboardHook::Remote,
            audio_playback: AudioPlayback::Off,
            audio_capture: true,
            redirect_printers: false,
            redirect_clipboard: false,
            redirect_drives: true,
            redirect_smart_cards: true,
            redirect_ports: true,
            connection_type: ConnectionType::Satellite,
            experience: Experience::preset(ConnectionType::Satellite),
            persistent_cache: false,
            auto_reconnect: false,
            server_authentication: ServerAuthentication::Refuse,
            gateway_usage: GatewayUsage::Always,
            gateway_host: "gw.example".to_owned(),
            always_prompt: true,
            unmodeled,
        }
    }

    #[test]
    fn server_names_are_checked_before_a_gateway_is_accepted() {
        for valid in [
            "gw",
            "gw.example.com",
            "10.0.0.1",
            "gw_1.example:443",
            "[::1]",
            "[::1]:3390",
        ] {
            assert!(is_valid_server_name(valid), "{valid}");
        }
        for invalid in [
            "",
            "gw example",
            ".gw",
            "gw-",
            "gw:",
            "gw:99999",
            "gw:+1",
            "::1",
            "[::1",
            "[gw]",
            "gw/path",
            &"a".repeat(257),
        ] {
            assert!(!is_valid_server_name(invalid), "{invalid}");
        }
    }

    #[test]
    fn a_port_in_the_address_is_split_from_the_host() {
        for (address, host, port) in [
            ("gw", "gw", None),
            ("gw:3390", "gw", Some(3390)),
            (" 10.0.0.1:443 ", "10.0.0.1", Some(443)),
            ("[::1]", "::1", None),
            ("[::1]:3390", "::1", Some(3390)),
        ] {
            assert_eq!(split_server_address(address), (host.to_owned(), port), "{address}");
        }
    }

    #[test]
    fn rdp_text_round_trip_keeps_modeled_and_unmodeled_settings() {
        let profile = customised();
        let text = ironrdp_rdpfile::write(&profile.to_properties());
        let parsed = ironrdp_rdpfile::parse(&text);
        assert!(parsed.errors.is_empty());
        assert_eq!(Profile::from_properties(&parsed.properties), profile);
    }

    #[test]
    fn prompt_for_credentials_is_the_always_ask_box() {
        // oracle: stock mstsc as probed: a file with "prompt for credentials:i:1" opens with "Always ask for credentials" checked.
        let parsed = ironrdp_rdpfile::parse("full address:s:host.example\nprompt for credentials:i:1\n");
        assert!(Profile::from_properties(&parsed.properties).always_prompt);
        assert!(!Profile::from_properties(&PropertySet::new()).always_prompt);
    }

    #[test]
    fn network_autodetect_selects_the_detect_connection_type() {
        let mut properties = PropertySet::new();
        properties.insert("connection type", 2);
        properties.insert("networkautodetect", 1);
        assert_eq!(
            Profile::from_properties(&properties).connection_type,
            ConnectionType::Detect
        );
    }

    #[test]
    fn performance_flags_follow_the_connection_speed_presets() {
        assert_eq!(Experience::preset(ConnectionType::Modem).performance_flags(), 0x0F);
        assert_eq!(
            Experience::preset(ConnectionType::Satellite).performance_flags(),
            0x07 | PERF_ENABLE_DESKTOP_COMPOSITION
        );
        assert_eq!(Experience::preset(ConnectionType::Lan).performance_flags(), 0x180);
    }

    #[test]
    fn dynamic_resolution_is_on_unless_the_file_turns_it_off() {
        // oracle: Microsoft's RDP file reference: `dynamic resolution` 1 (default) updates the session size, 0 keeps it static.
        assert!(Profile::default().dynamic_resolution());
        let mut properties = PropertySet::new();
        properties.insert("dynamic resolution", 0);
        let profile = Profile::from_properties(&properties);
        assert!(!profile.dynamic_resolution());
        assert_eq!(profile.to_properties().get::<i32>("dynamic resolution"), Some(0));
        properties.insert("dynamic resolution", 1);
        assert!(Profile::from_properties(&properties).dynamic_resolution());
    }

    #[test]
    fn smart_sizing_is_off_unless_the_file_turns_it_on() {
        // oracle: Microsoft's RDP file reference: `smart sizing` 0 (default) keeps the desktop unscaled, 1 scales it to the window.
        assert!(!Profile::default().smart_sizing());
        let mut properties = PropertySet::new();
        properties.insert("smart sizing", 1);
        let profile = Profile::from_properties(&properties);
        assert!(profile.smart_sizing());
        assert_eq!(profile.to_properties().get::<i32>("smart sizing"), Some(1));
        properties.insert("smart sizing", 0);
        assert!(!Profile::from_properties(&properties).smart_sizing());
    }

    #[test]
    fn out_of_range_values_fall_back_to_the_defaults() {
        let mut properties = PropertySet::new();
        properties.insert("desktopwidth", 90_000);
        properties.insert("session bpp", 31);
        properties.insert("authentication level", 7);
        let profile = Profile::from_properties(&properties);
        let default = Profile::default();
        assert_eq!(profile.desktop_width, default.desktop_width);
        assert_eq!(profile.color_depth, default.color_depth);
        assert_eq!(profile.server_authentication, default.server_authentication);
    }

    #[test]
    fn unsupported_requests_name_what_the_file_asks_for() {
        let mut properties = PropertySet::new();
        properties.insert("restrictedadmin", 1);
        properties.insert("remoteguard", 0);
        properties.insert("audiomode", 1);
        let profile = Profile::from_properties(&properties);
        assert_eq!(
            profile.unsupported_requests(),
            ["restricted administration mode", "playing audio on the remote computer"]
        );
    }

    #[test]
    fn a_drive_selection_other_than_all_drives_shares_none_and_is_saved_unchanged() {
        // oracle: Microsoft's RDP file reference: `drivestoredirect` "*" shares all drives, while "C:\;" names only C:.
        let mut properties = PropertySet::new();
        properties.insert("drivestoredirect", "C:\\;");
        let profile = Profile::from_properties(&properties);
        assert!(!profile.redirect_drives);
        assert!(
            profile
                .unsupported_requests()
                .contains(&"sharing only some local drives")
        );
        assert_eq!(profile.to_properties().get::<&str>("drivestoredirect"), Some("C:\\;"));

        properties.insert("drivestoredirect", "*");
        assert!(Profile::from_properties(&properties).redirect_drives);
    }

    #[test]
    fn string_valued_device_requests_are_reported_as_unsupported() {
        // oracle: Microsoft's RDP file reference: `devicestoredirect` and `usbdevicestoredirect` take "*" or device IDs.
        let mut properties = PropertySet::new();
        properties.insert("devicestoredirect", "*");
        properties.insert("usbdevicestoredirect", "");
        assert_eq!(
            Profile::from_properties(&properties).unsupported_requests(),
            ["plug-and-play device redirection"]
        );
    }

    #[test]
    fn unsupported_gateway_modes_are_reported_when_loading_a_profile() {
        // oracle: gatewayusagemethod 2 detects a gateway and 3 uses system defaults; neither is direct-only.
        let mut properties = PropertySet::new();
        for mode in [2, 3] {
            properties.insert("gatewayusagemethod", mode);
            assert!(
                Profile::from_properties(&properties)
                    .unsupported_requests()
                    .contains(&"automatic or default RD Gateway selection")
            );
        }
        properties.insert("gatewayusagemethod", 4);
        assert!(
            !Profile::from_properties(&properties)
                .unsupported_requests()
                .contains(&"automatic or default RD Gateway selection")
        );
    }

    #[test]
    fn control_color_depth_is_limited_to_what_it_accepts() {
        for depth in ColorDepth::ALL {
            assert!(matches!(depth.control_bits(), 16 | 32), "{depth:?}");
        }
        assert_eq!(ColorDepth::Bits24.control_bits(), 32);
        assert_eq!(ColorDepth::Bits15.control_bits(), 16);
    }

    #[test]
    fn public_mode_keeps_the_bitmap_cache_off_for_profiles_imported_after_startup() {
        let mut properties = PropertySet::new();
        properties.insert("bitmapcachepersistenable", 1);
        let imported = Profile::from_properties(&properties);
        assert!(imported.persistent_cache);

        let edited = Profile {
            persistent_cache: true,
            ..Profile::default()
        };
        for mut profile in [imported, edited] {
            let mut public = profile.clone();
            public.restrict_for_public_mode();
            assert!(!public.persistent_cache);
            assert!(profile.persistent_cache);
            profile.restrict_for_public_mode();
            assert!(!profile.persistent_cache);
        }
    }

    #[test]
    fn desktop_size_is_clamped_and_aligned() {
        assert_eq!(Profile::desktop_size_for(1921, 1081), (1920, 1080));
        assert_eq!(
            Profile::desktop_size_for(10, 99_999),
            (MIN_DESKTOP_SIZE, MAX_DESKTOP_SIZE)
        );
    }
}
