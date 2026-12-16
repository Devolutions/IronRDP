//! ShellExecute redirection and RemoteApp auxiliary redirection wiring.
//!
//! The session host opens URIs on the client through `Microsoft::Windows::RDS::ShellExecuteRedirection`, within an
//! allow-list configured like Windows App's, and raises the priority of desktop composition through
//! `Microsoft::Windows::RDS::RemoteAppAuxRedirection` in RemoteApp sessions.

use ironrdp_dvc::DrdynvcClient;
use ironrdp_propertyset::PropertySet;
use ironrdp_rdsext::remoteapp_aux::{RemoteAppAuxClient, RemoteAppAuxHandler, SUPER_WET_INK_PARAMETERS_SIZE};
use ironrdp_rdsext::shell_execute::ShellExecuteClient;
pub use ironrdp_rdsext::shell_execute::UriDecision;
pub use ironrdp_rdsext_native::mmcss::{MmcssThread, PRESENTATION_TASK, set_desktop_composition_mmcss};
use ironrdp_rdsext_native::shell_execute::{ShellExecuteBackend, UriLauncher};
pub use ironrdp_rdsext_native::shell_execute::{UriAllowList, UriLaunchRequest, UriLaunchState};
use tracing::debug;

use crate::output_channel::OutputEventSender;
use crate::rdp::RdpOutputEvent;

/// Where the URI allow-list comes from, as Windows App's `UriAllowListState` setting selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UriAllowListSource {
    /// No rules: the channel stays off.
    #[default]
    None,
    /// [`UriRedirectionConfig::allow_list`], the `UriAllowList` setting (state 1).
    Setting,
    /// [`UriRedirectionConfig::broker_allow_list`], the broker's `shellExecuteRedirectionClientSettings.uriAllowList`
    /// (state 2).
    Broker,
}

impl UriAllowListSource {
    /// Maps a `UriAllowListState` value; values other than 1 and 2 select no rules.
    pub fn from_state(state: i64) -> Self {
        match state {
            1 => Self::Setting,
            2 => Self::Broker,
            _ => Self::None,
        }
    }
}

/// ShellExecute redirection settings, after Windows App's `UriRedirection`, `UriAllowListState` and `UriAllowList`.
///
/// The `.rdp` properties `uriredirection:i:`, `uriallowliststate:i:` and `uriallowlist:s:` set them.
/// The channel is registered only when it is enabled and the selected allow-list holds a rule, as Windows App
/// declines the channel otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UriRedirectionConfig {
    /// `UriRedirection`: whether the session host may open URIs on the client.
    pub enabled: bool,
    /// `UriAllowListState`: which rules apply.
    pub allow_list_source: UriAllowListSource,
    /// `UriAllowList`: rules separated by `|`; see [`UriAllowList`] for their form.
    pub allow_list: String,
    /// The rules an Azure Virtual Desktop broker returned.
    pub broker_allow_list: Vec<String>,
    /// Waits for the front end to call [`UriLaunchRequest::launch`] before opening an allowed URI, instead of opening
    /// it at once.
    pub confirm: bool,
}

impl UriRedirectionConfig {
    /// The rules in effect, or `None` when the channel stays off.
    pub fn effective_allow_list(&self) -> Option<UriAllowList> {
        if !self.enabled {
            return None;
        }
        let allow_list = match self.allow_list_source {
            UriAllowListSource::None => return None,
            UriAllowListSource::Setting => UriAllowList::from_pipe_separated(&self.allow_list),
            UriAllowListSource::Broker => {
                let mut allow_list = UriAllowList::default();
                for rule in &self.broker_allow_list {
                    allow_list.push(rule);
                }
                allow_list
            }
        };
        (!allow_list.is_empty()).then_some(allow_list)
    }
}

/// Reads the ShellExecute redirection settings from `.rdp` properties.
pub(crate) fn apply_properties(config: &mut UriRedirectionConfig, properties: &PropertySet) {
    if let Some(enabled) = properties.get::<bool>("uriredirection") {
        config.enabled = enabled;
    }
    if let Some(state) = properties.get::<i64>("uriallowliststate") {
        config.allow_list_source = UriAllowListSource::from_state(state);
    }
    if let Some(allow_list) = properties.get::<&str>("uriallowlist") {
        allow_list.clone_into(&mut config.allow_list);
    }
}

/// Reads the rules of a broker's `shellExecuteRedirectionClientSettings` object, skipping elements of
/// `uriAllowList` that are not strings, as Windows App does.
#[cfg(all(feature = "gateway", feature = "entra-auth"))]
pub(crate) fn broker_allow_list(settings: &serde_json::Value) -> Vec<String> {
    settings
        .get("uriAllowList")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// Registers the ShellExecute redirection channel, and in RemoteApp sessions the RemoteApp auxiliary redirection
/// channel, as configured.
pub(crate) fn attach(
    output_event_sender: &OutputEventSender,
    mut drdynvc: DrdynvcClient,
    uri_redirection: &UriRedirectionConfig,
    remoteapp_aux_redirection: bool,
    remote_application_mode: bool,
) -> DrdynvcClient {
    if let Some(allow_list) = uri_redirection.effective_allow_list() {
        debug!(rules = allow_list.len(), "Registering ShellExecute redirection");
        let output_event_sender = output_event_sender.clone();
        let backend = ShellExecuteBackend::new(
            allow_list,
            UriLauncher::new(),
            uri_redirection.confirm,
            Box::new(move |request| output_event_sender.defer(RdpOutputEvent::UriRedirectionRequested(request))),
        );
        drdynvc = drdynvc.with_dynamic_channel(ShellExecuteClient::new(Box::new(backend)));
    }

    // The Windows client accepts the channel only in RemoteApp sessions.
    if remoteapp_aux_redirection && remote_application_mode {
        drdynvc = drdynvc.with_dynamic_channel(RemoteAppAuxClient::new(Box::new(CompositionPriority {
            output_event_sender: output_event_sender.clone(),
        })));
    }

    drdynvc
}

/// Applies the session host's composition priority, as the Windows Remote Desktop client does, and tells the front
/// end so it can raise its presentation thread.
struct CompositionPriority {
    output_event_sender: OutputEventSender,
}

impl RemoteAppAuxHandler for CompositionPriority {
    fn set_mmcss(&mut self, enabled: bool) {
        // The front end follows the composition priority, so it hears only of a change that took effect.
        match set_desktop_composition_mmcss(enabled) {
            Ok(()) => {
                debug!(enabled, "Changed the desktop composition priority");
                self.output_event_sender
                    .defer(RdpOutputEvent::PresentationPriorityChanged { raised: enabled });
            }
            Err(error) => debug!(%error, enabled, "Unable to change the desktop composition priority"),
        }
    }

    fn super_wet_ink_created(&mut self, window: u64, _parameters: &[u8; SUPER_WET_INK_PARAMETERS_SIZE]) {
        debug!(window, "Session host created a super wet ink surface");
    }

    fn super_wet_ink_destroyed(&mut self, window: u64) {
        debug!(window, "Session host destroyed a super wet ink surface");
    }
}
