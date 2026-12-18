//! The command line, with the switches and limits of the stock client where this client has the matching feature.

use core::fmt;
use std::path::PathBuf;

use crate::engine::Engine;
use crate::profile::{GatewayUsage, MAX_DESKTOP_SIZE, MIN_DESKTOP_SIZE, Profile};

/// The size a missing `/w` or `/h` falls back to when only the other one is given.
const DEFAULT_WIDTH: i32 = 800;
const DEFAULT_HEIGHT: i32 = 600;
const MAX_GATEWAY_LENGTH: usize = 256;

/// Switches the stock client has and this client does not, so a connection cannot silently differ from what was asked for.
const UNSUPPORTED_FLAGS: &[&str] = &[
    "admin",
    "console",
    "restrictedadmin",
    "remoteguard",
    "control",
    "noconsentprompt",
    "span",
    "web",
    "trustedzone",
    "appcontainer",
    "regserver",
    "unregserver",
    "embedding",
    "dpiunaware",
    "wslg",
    "silent",
    "migrate",
    "c",
    "l",
    "s",
];

/// Unsupported switches that carry a value, which must be skipped so it is not taken for a file name.
const UNSUPPORTED_VALUES: &[&str] = &[
    "shadow",
    "otpcookie",
    "authcookie",
    "webfilename",
    "remotefile",
    "remotecmdline",
    "clxcmdline",
    "clxdll",
    "plugin",
    "wslgsharedmemorypath",
    "hvsocketserviceid",
];

/// What the program does once it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Start {
    /// Show the connection dialog.
    Dialog,
    /// Connect at once without showing the dialog.
    Connect,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Command {
    /// An `.rdp` file to connect with.
    pub(crate) file: Option<PathBuf>,
    /// An `.rdp` file to edit in the dialog instead of connecting.
    pub(crate) edit: Option<PathBuf>,
    pub(crate) server: Option<String>,
    pub(crate) gateway: Option<String>,
    pub(crate) full_screen: bool,
    pub(crate) width: Option<i32>,
    pub(crate) height: Option<i32>,
    pub(crate) multimon: bool,
    pub(crate) hide_bar: bool,
    pub(crate) public: bool,
    /// Whether to ask for credentials even when some are saved, for this run only.
    pub(crate) prompt: bool,
    /// The control to host for this run, instead of the saved choice.
    pub(crate) engine: Option<Engine>,
    /// Switches that are understood but not available here.
    pub(crate) unsupported: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UsageError {
    /// A switch the client has never had.
    Unknown(String),
    /// A switch that needs a value and has none, or whose value is not valid.
    Value(&'static str),
    /// Two settings that cannot be combined, or a second file name.
    Conflict(&'static str),
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(switch) => write!(f, "The switch {switch} is not recognized."),
            Self::Value(message) | Self::Conflict(message) => f.write_str(message),
        }
    }
}

/// The text that explains the switches, shown with every command line error.
pub(crate) const USAGE: &str = "Usage: ironrdp-mstsc [<file.rdp>] [/v:<computer>[:<port>]] [/g:<gateway>] [/f] \
    [/w:<width> /h:<height>] [/multimon] [/noBBar] [/public] [/prompt] [/engine:ironrdp|mstscax] [/edit <file.rdp>]\n\n\
    Giving a file or a computer connects at once, and /edit opens the file in the dialog instead.\n\
    A width without a height (or the reverse) is completed with 800 by 600, and sizes are kept between 200 and 8192.\n\
    A width and height make the window a normal window unless /f is given.\n\
    /public remembers nothing: it neither uses nor saves credentials, user name hints, certificate exceptions, or the bitmap cache, \
    leaves the recent computers and Default.rdp unchanged, and still lists the recent computers.\n\
    /prompt asks for credentials even when some are saved for the computer.\n\
    /engine picks the control that draws the session for this run: the IronRDP control built into this program, or mstscax.dll from Windows.";

impl Command {
    pub(crate) fn parse<I>(args: I) -> Result<Self, UsageError>
    where
        I: IntoIterator<Item = String>,
    {
        let mut command = Self::default();
        let mut width = 0;
        let mut height = 0;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let Some(body) = arg.strip_prefix(['/', '-']) else {
                if command.file.replace(PathBuf::from(&arg)).is_some() {
                    return Err(UsageError::Conflict("Only one file name can be given."));
                }
                continue;
            };
            let (name, inline) = match body.split_once([':', '=']) {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (body, None),
            };
            let name = name.to_ascii_lowercase();
            let mut value = |what: &'static str| {
                inline
                    .clone()
                    .or_else(|| args.next())
                    .filter(|value| !value.is_empty())
                    .ok_or(UsageError::Value(what))
            };
            match name.as_str() {
                "v" => {
                    let server = value("The /v switch needs the name of a computer.")?;
                    let server = server.trim_start_matches('\\');
                    if server.is_empty() {
                        return Err(UsageError::Value("The /v switch needs the name of a computer."));
                    }
                    command.server = Some(server.to_owned());
                }
                "g" => {
                    let gateway = value("The /g switch needs the name of a gateway.")?;
                    if gateway.chars().count() > MAX_GATEWAY_LENGTH {
                        return Err(UsageError::Value("The gateway name is too long."));
                    }
                    command.gateway = Some(gateway);
                }
                "w" => width = number(&value("The /w switch needs a width in pixels.")?)?,
                "h" => height = number(&value("The /h switch needs a height in pixels.")?)?,
                "edit" => command.edit = Some(PathBuf::from(value("The /edit switch needs a file name.")?)),
                "f" | "fullscreen" => command.full_screen = true,
                "multimon" => command.multimon = true,
                "nobbar" => command.hide_bar = true,
                "public" => command.public = true,
                "engine" => {
                    let name = value("The /engine switch needs ironrdp or mstscax.")?;
                    command.engine = Some(
                        Engine::from_switch_value(&name)
                            .ok_or(UsageError::Value("The /engine switch accepts ironrdp or mstscax."))?,
                    );
                }
                "prompt" => command.prompt = true,
                other if UNSUPPORTED_FLAGS.contains(&other) => command.unsupported.push(format!("/{other}")),
                other if UNSUPPORTED_VALUES.contains(&other) => {
                    value("An unsupported switch needs a value.")?;
                    command.unsupported.push(format!("/{other}"));
                }
                _ => return Err(UsageError::Unknown(arg)),
            }
        }
        command.set_size(width, height);
        if command.edit.is_some() && command.public {
            return Err(UsageError::Conflict("A file cannot be edited in public mode."));
        }
        if command.edit.is_some() && command.file.is_some() {
            return Err(UsageError::Conflict(
                "Give the file with /edit or on its own, not both.",
            ));
        }
        Ok(command)
    }

    /// Completes a lone width or height and keeps the size inside the range the server accepts.
    fn set_size(&mut self, width: i32, height: i32) {
        if width == 0 && height == 0 {
            return;
        }
        let width = if width == 0 { DEFAULT_WIDTH } else { width };
        let height = if height == 0 { DEFAULT_HEIGHT } else { height };
        self.width = Some(width.clamp(MIN_DESKTOP_SIZE, MAX_DESKTOP_SIZE));
        self.height = Some(height.clamp(MIN_DESKTOP_SIZE, MAX_DESKTOP_SIZE));
    }

    pub(crate) fn start(&self) -> Start {
        if self.edit.is_none() && (self.file.is_some() || self.server.is_some()) {
            Start::Connect
        } else {
            Start::Dialog
        }
    }

    /// The file whose settings the dialog starts from, if any.
    pub(crate) fn source(&self) -> Option<&PathBuf> {
        self.edit.as_ref().or(self.file.as_ref())
    }

    /// Lays the switches over the settings read from the file or the default profile.
    pub(crate) fn apply(&self, profile: &mut Profile) {
        if let Some(server) = &self.server {
            profile.address.clone_from(server);
        }
        if let Some(gateway) = &self.gateway {
            profile.gateway_host.clone_from(gateway);
            profile.gateway_usage = GatewayUsage::Always;
        }
        if let (Some(width), Some(height)) = (self.width, self.height) {
            profile.desktop_width = width;
            profile.desktop_height = height;
            profile.full_screen = false;
        }
        if self.full_screen {
            profile.full_screen = true;
        }
        if self.multimon {
            profile.use_multimon = true;
        }
        if self.hide_bar {
            profile.show_connection_bar = false;
        }
        if self.public {
            profile.restrict_for_public_mode();
        }
    }
}

fn number(text: &str) -> Result<i32, UsageError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(UsageError::Value("A size must be a whole number of pixels."));
    }
    text.parse()
        .map_err(|_| UsageError::Value("A size must be a whole number of pixels."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, UsageError> {
        Command::parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn values_follow_a_colon_an_equals_sign_or_a_space() {
        for args in [&["/v:host"][..], &["-v=host"], &["/V", "host"], &["/v:\\\\host"]] {
            assert_eq!(parse(args).expect("parse").server.as_deref(), Some("host"));
        }
    }

    #[test]
    fn a_lone_dimension_is_completed_and_clamped() {
        let width_only = parse(&["/w:1280"]).expect("parse");
        assert_eq!(
            (width_only.width, width_only.height),
            (Some(1280), Some(DEFAULT_HEIGHT))
        );
        let height_only = parse(&["/h:900"]).expect("parse");
        assert_eq!(
            (height_only.width, height_only.height),
            (Some(DEFAULT_WIDTH), Some(900))
        );
        let extremes = parse(&["/w:50", "/h:99999"]).expect("parse");
        assert_eq!((extremes.width, extremes.height), (Some(200), Some(8192)));
        let zero = parse(&["/w:0", "/h:0"]).expect("parse");
        assert_eq!((zero.width, zero.height), (None, None));
    }

    #[test]
    fn a_size_makes_a_window_unless_full_screen_is_requested() {
        let mut profile = Profile::default();
        assert!(profile.full_screen);
        parse(&["/w:1024", "/h:768"]).expect("parse").apply(&mut profile);
        assert!(!profile.full_screen);
        assert_eq!((profile.desktop_width, profile.desktop_height), (1024, 768));
        parse(&["/w:1024", "/h:768", "/f"]).expect("parse").apply(&mut profile);
        assert!(profile.full_screen);
    }

    #[test]
    fn a_file_or_a_computer_connects_and_edit_opens_the_dialog() {
        assert_eq!(parse(&[]).expect("parse").start(), Start::Dialog);
        assert_eq!(parse(&["work.rdp"]).expect("parse").start(), Start::Connect);
        assert_eq!(parse(&["/v:host"]).expect("parse").start(), Start::Connect);
        let edit = parse(&["/edit", "work.rdp"]).expect("parse");
        assert_eq!(edit.start(), Start::Dialog);
        assert_eq!(
            edit.source().map(|path| path.to_string_lossy().into_owned()).as_deref(),
            Some("work.rdp")
        );
    }

    #[test]
    fn bad_switches_are_usage_errors() {
        assert!(matches!(parse(&["/bogus"]), Err(UsageError::Unknown(_))));
        assert!(matches!(parse(&["/w:12x"]), Err(UsageError::Value(_))));
        assert!(matches!(parse(&["/v"]), Err(UsageError::Value(_))));
        assert!(matches!(
            parse(&["/edit", "a.rdp", "/public"]),
            Err(UsageError::Conflict(_))
        ));
        assert!(matches!(parse(&["a.rdp", "b.rdp"]), Err(UsageError::Conflict(_))));
        assert!(matches!(
            parse(&["a.rdp", "/edit", "b.rdp"]),
            Err(UsageError::Conflict(_))
        ));
    }

    #[test]
    fn switches_without_a_matching_feature_are_reported_with_their_values_skipped() {
        let command = parse(&["/v:host", "/shadow:3", "/admin", "/span"]).expect("parse");
        assert_eq!(command.unsupported, ["/shadow", "/admin", "/span"]);
        assert_eq!(command.file, None);
    }

    #[test]
    fn the_engine_switch_names_one_of_the_two_controls() {
        assert_eq!(parse(&[]).expect("parse").engine, None);
        assert_eq!(
            parse(&["/engine:mstscax"]).expect("parse").engine,
            Some(Engine::Microsoft)
        );
        assert_eq!(
            parse(&["/ENGINE", "IronRDP"]).expect("parse").engine,
            Some(Engine::IronRdp)
        );
        assert!(matches!(parse(&["/engine:rdp"]), Err(UsageError::Value(_))));
        assert!(matches!(parse(&["/engine"]), Err(UsageError::Value(_))));
    }

    #[test]
    fn public_mode_turns_off_the_bitmap_cache() {
        let mut profile = Profile::default();
        assert!(profile.persistent_cache);
        parse(&["/public"]).expect("parse").apply(&mut profile);
        assert!(!profile.persistent_cache);
    }
}
