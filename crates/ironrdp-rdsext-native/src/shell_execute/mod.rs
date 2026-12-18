//! The ShellExecute redirection handler: the allow-list, the launch limits, and the report to the front end.

mod allow_list;
mod launcher;

use ironrdp_rdsext::shell_execute::{ShellExecuteHandler, UriDecision};
use tracing::debug;

pub use self::allow_list::{MAX_URI_LENGTH, UriAllowList};
pub use self::launcher::{
    LaunchSlot, MAX_OUTSTANDING_LAUNCHES, MAX_QUEUED_URI_BYTES, UriLauncher, UriOpener, open_uri,
};

/// Answers ShellExecute redirection requests like Windows App, and opens accepted URIs with a [`UriLauncher`].
///
/// A URI the allow-list does not cover, or longer than [`MAX_URI_LENGTH`] UTF-16 code units, is refused as not
/// allowed; a request past the launcher's limits is refused as busy.
/// Every request is reported to the `report` callback as a [`UriLaunchRequest`].
///
/// With confirmation on, an allowed URI is not opened until the front end calls [`UriLaunchRequest::launch`].
/// The server is still told the request was accepted, because Windows App answers before the shell runs and never
/// reports a launch that does not happen.
pub struct ShellExecuteBackend {
    allow_list: UriAllowList,
    launcher: UriLauncher,
    confirm: bool,
    report: Box<dyn FnMut(UriLaunchRequest) + Send>,
}

impl core::fmt::Debug for ShellExecuteBackend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ShellExecuteBackend")
            .field("allow_list", &self.allow_list)
            .field("launcher", &self.launcher)
            .field("confirm", &self.confirm)
            .finish_non_exhaustive()
    }
}

impl ShellExecuteBackend {
    pub fn new(
        allow_list: UriAllowList,
        launcher: UriLauncher,
        confirm: bool,
        report: Box<dyn FnMut(UriLaunchRequest) + Send>,
    ) -> Self {
        Self {
            allow_list,
            launcher,
            confirm,
            report,
        }
    }

    fn decide(&self, uri: &str) -> (UriLaunchState, Option<LaunchSlot>) {
        if !(uri.encode_utf16().count() <= MAX_URI_LENGTH && self.allow_list.covers(uri)) {
            return (UriLaunchState::Refused(UriDecision::NotAllowed), None);
        }
        let Some(slot) = self.launcher.reserve(uri) else {
            return (UriLaunchState::Refused(UriDecision::Busy), None);
        };
        if self.confirm {
            return (UriLaunchState::AwaitingConfirmation, Some(slot));
        }
        if slot.launch() {
            (UriLaunchState::Launched, None)
        } else {
            (UriLaunchState::Refused(UriDecision::Failed), None)
        }
    }
}

impl ShellExecuteHandler for ShellExecuteBackend {
    fn uri_requested(&mut self, request_id: u32, uri: &str) -> UriDecision {
        let (state, slot) = self.decide(uri);
        debug!(request_id, ?state, "Handled a redirected URI");
        (self.report)(UriLaunchRequest {
            request_id,
            uri: uri.to_owned(),
            state,
            slot,
        });
        state.decision()
    }
}

/// What the client did with a redirected URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriLaunchState {
    /// The URI is being opened.
    Launched,
    /// The URI is allowed and waits for [`UriLaunchRequest::launch`].
    AwaitingConfirmation,
    /// The client refused the URI for this reason.
    Refused(UriDecision),
}

impl UriLaunchState {
    /// The answer the server gets: an allowed URI is accepted whether it opens now or waits for confirmation.
    fn decision(self) -> UriDecision {
        match self {
            Self::Launched | Self::AwaitingConfirmation => UriDecision::Launch,
            Self::Refused(decision) => decision,
        }
    }
}

/// A session host's request to open a URI on the client, as the client handled it.
///
/// While [`Self::state`] is [`UriLaunchState::AwaitingConfirmation`], [`Self::launch`] opens the URI and dropping the
/// request discards it.
/// The pending URI counts against the launch limits until then.
pub struct UriLaunchRequest {
    request_id: u32,
    uri: String,
    state: UriLaunchState,
    slot: Option<LaunchSlot>,
}

impl core::fmt::Debug for UriLaunchRequest {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UriLaunchRequest")
            .field("request_id", &self.request_id)
            .field("uri", &self.uri)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl UriLaunchRequest {
    /// The identifier the session host gave the request.
    pub fn request_id(&self) -> u32 {
        self.request_id
    }

    /// The URI the session host asked to open.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// What the client did with the URI.
    pub fn state(&self) -> UriLaunchState {
        self.state
    }

    /// Opens a URI that awaits confirmation, and returns whether its launch was scheduled.
    ///
    /// Returns `false` for a request in any other state.
    pub fn launch(self) -> bool {
        self.slot.is_some_and(LaunchSlot::launch)
    }

    /// Discards a URI that awaits confirmation.
    pub fn decline(self) {}
}
