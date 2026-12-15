//! UI Automation notify, named pipe redirection and monitor configuration wiring.
//!
//! The channels follow the Windows App client:
//! `Microsoft::Windows::RDS::Notify` tells the session that the user pressed Ctrl+Alt+Home,
//! `Microsoft::Windows::RDS::NamedPipe` connects session processes to local pipe servers, and
//! `Microsoft::Windows::RDS::MonitorConfiguration` describes the client's monitors next to display control.

use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DrdynvcClient, DvcClientProcessor, DvcMessage, DvcMessageBatch, DvcProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_propertyset::PropertySet;
use ironrdp_rdsext::monitor_config::client::{MonitorConfigClient, MonitorConfigHandler, MonitorConfigOptions};
use ironrdp_rdsext::monitor_config::pdu::{CapsVersion, MonitorRecord};
use ironrdp_rdsext::named_pipe::client::NamedPipeClient;
use ironrdp_rdsext::notify::NotifyClient;
use ironrdp_rdsext_native::monitors::{DescriptionOptions, LayoutMonitor, MonitorDescription};
pub use ironrdp_rdsext_native::named_pipe::{OPEN_PIPE_TIMEOUT, PipeEvent, SharedPipe};
use ironrdp_rdsext_native::named_pipe::{PipeBridge, PipeBridgeHandle};
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionResult};
use ironrdp_svc::SvcMessage;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::rdp::{RdpInputEvent, RdpInputSender};

/// Monitor configuration settings.
///
/// The `.rdp` properties `enablemonitorincrementalupdates:i:`, `enablemonitoredid:i:` and `enablemonitorhdr:i:`
/// set the options, after the Windows App connection properties of the same names; nothing in a `.rdp` file enables
/// the channel itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MonitorConfigurationConfig {
    /// Registers the `Microsoft::Windows::RDS::MonitorConfiguration` channel.
    pub enabled: bool,
    /// `EnableMonitorIncrementalUpdates`: sends only the changes when the layout changes.
    pub incremental_updates: bool,
    /// `EnableMonitorEdid`: includes each monitor's EDID.
    pub edid: bool,
    /// `EnableMonitorHdr`: includes each monitor's SDR white level.
    pub hdr: bool,
}

/// Reads the monitor configuration options from `.rdp` properties.
pub(crate) fn apply_properties(config: &mut MonitorConfigurationConfig, properties: &PropertySet) {
    if let Some(enabled) = properties.get::<bool>("enablemonitorincrementalupdates") {
        config.incremental_updates = enabled;
    }
    if let Some(enabled) = properties.get::<bool>("enablemonitoredid") {
        config.edid = enabled;
    }
    if let Some(enabled) = properties.get::<bool>("enablemonitorhdr") {
        config.hdr = enabled;
    }
}

/// Registers the notify, named pipe and monitor configuration channels, as configured.
///
/// Named pipe redirection moves the bytes on the tokio runtime the call runs in, so configuring shared pipes without
/// one fails.
pub(crate) fn attach(
    input_sender: &RdpInputSender,
    mut drdynvc: DrdynvcClient,
    channels: &crate::config::ChannelConfig,
    connector: &ironrdp_connector::Config,
) -> ironrdp_connector::ConnectorResult<DrdynvcClient> {
    if channels.uia_notify {
        drdynvc = drdynvc.with_dynamic_channel(NotifyClient::new());
    }

    if !channels.named_pipes.is_empty() {
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            ironrdp_connector::general_err!("named pipe redirection needs a tokio runtime").with_source(error)
        })?;
        let (events, mut received) = mpsc::channel(64);
        let (bridge, handle) = PipeBridge::new(channels.named_pipes.clone(), events, runtime.clone());
        let input_sender = input_sender.clone();
        // The forwarder ends when the session stops reading input or the channel's processor is dropped.
        runtime.spawn(async move {
            while let Some(event) = received.recv().await {
                if !input_sender.send(RdpInputEvent::NamedPipe(event)).await {
                    break;
                }
            }
        });
        drdynvc = drdynvc.with_dynamic_channel(NamedPipeChannel {
            client: NamedPipeClient::new(Box::new(bridge)),
            bridge: handle,
        });
    }

    let monitor_configuration = channels.monitor_configuration;
    if monitor_configuration.enabled {
        let state = Arc::new(Mutex::new(LayoutState {
            layout: initial_layout(connector),
            options: DescriptionOptions {
                edid: monitor_configuration.edid,
                hdr: monitor_configuration.hdr,
            },
            sent: Vec::new(),
        }));
        drdynvc = drdynvc.with_dynamic_channel(MonitorConfigChannel {
            client: MonitorConfigClient::new(
                MonitorConfigOptions {
                    incremental_updates: monitor_configuration.incremental_updates,
                },
                Box::new(LayoutHandler {
                    state: Arc::clone(&state),
                }),
            ),
            state,
            device_scale_factor: connector.device_scale_factor,
            layout_changed: false,
        });
    }

    Ok(drdynvc)
}

/// Sends the UI Automation notification, or nothing when the channel is closed.
pub(crate) fn notify(active_stage: &mut ActiveStage) -> Option<DvcMessageBatch> {
    let Some(dvc) = active_stage.get_dvc::<NotifyClient>() else {
        debug!("Dropping a UI Automation notification because the notify channel is not open");
        return None;
    };
    let channel_id = dvc.channel_id();
    dvc.processor()
        .notify()
        .and_then(|messages| DvcMessageBatch::try_new(channel_id, messages))
        .inspect_err(|error| warn!(%error, "Unable to send a UI Automation notification"))
        .ok()
}

/// Applies named pipe work done off the session loop.
pub(crate) fn named_pipe_event(active_stage: &mut ActiveStage, event: PipeEvent) -> Option<DvcMessageBatch> {
    let Some(mut dvc) = active_stage.get_dvc_mut::<NamedPipeChannel>() else {
        debug!(?event, "Dropping a named pipe event because the channel is not open");
        return None;
    };
    let channel_id = dvc.channel_id();
    dvc.processor_mut()
        .apply(event)
        .and_then(|messages| DvcMessageBatch::try_new(channel_id, messages))
        .inspect_err(|error| warn!(%error, "Unable to send named pipe PDUs"))
        .ok()
        .filter(|batch| !batch.messages().is_empty())
}

/// The last monitor layout the session asked for that the monitor configuration channel has not taken yet.
///
/// The channel's processor is out of reach until the server opens the channel, and again while it is closed, so the
/// session loop keeps the layout until then.
#[derive(Debug, Default)]
pub(crate) struct PendingLayout(Option<RequestedLayout>);

/// A monitor layout the session asked for.
#[derive(Debug)]
enum RequestedLayout {
    /// The single desktop, resized.
    Desktop {
        width: u16,
        height: u16,
        physical_size: Option<(u32, u32)>,
        scale_factor: u32,
    },
    Monitors(Vec<LayoutMonitor>),
}

impl PendingLayout {
    /// Hands the layout to the channel, if it is open.
    fn apply(&mut self, active_stage: &mut ActiveStage) {
        if self.0.is_none() {
            return;
        }
        if let Some(mut dvc) = active_stage.get_dvc_mut::<MonitorConfigChannel>() {
            if let Some(requested) = self.0.take() {
                let processor = dvc.processor_mut();
                let layout = match requested {
                    // The resize gives no device scale factor, so the configured one stays.
                    RequestedLayout::Desktop {
                        width,
                        height,
                        physical_size,
                        scale_factor,
                    } => vec![desktop_monitor(
                        width,
                        height,
                        physical_size,
                        scale_factor,
                        processor.device_scale_factor,
                    )],
                    RequestedLayout::Monitors(monitors) => monitors,
                };
                processor.set_layout(layout);
            }
        }
    }
}

/// Records the monitor layout an input event asks for, so the monitor configuration channel describes it.
///
/// UNTESTED: a layout requested while the channel is closed waits in `pending` and is what the channel describes once
/// it opens. No client test drives an `ActiveStage` through this path; check it when changing where the layout is
/// kept.
pub(crate) fn observe_input(active_stage: &mut ActiveStage, event: &RdpInputEvent, pending: &mut PendingLayout) {
    let layout = match event {
        RdpInputEvent::Resize {
            width,
            height,
            scale_factor,
            physical_size,
        } => RequestedLayout::Desktop {
            width: *width,
            height: *height,
            physical_size: *physical_size,
            scale_factor: *scale_factor,
        },
        RdpInputEvent::MonitorLayout(layout) => RequestedLayout::Monitors(
            layout
                .monitors()
                .iter()
                .map(|monitor| {
                    let (left, top) = monitor.position().unwrap_or_default();
                    let (width, height) = monitor.dimensions();
                    LayoutMonitor {
                        left,
                        top,
                        width,
                        height,
                        physical_size: monitor.physical_dimensions(),
                        desktop_scale_factor: monitor.desktop_scale_factor(),
                        device_scale_factor: monitor.device_scale_factor().map(|factor| factor.value()),
                    }
                })
                .collect(),
        ),
        _ => return,
    };
    pending.0 = Some(layout);
    pending.apply(active_stage);
}

/// Sends the monitor configuration for a changed layout with the iteration, first handing the channel a layout that
/// waited for it to open.
///
/// The update becomes `dvc_batch` when the iteration has no other dynamic channel batch, and leaves in a frame of its
/// own appended to `outputs` otherwise.
/// Returns whether `dvc_batch` now holds it, in which case it must be routed for the monitor configuration channel
/// rather than for the request that produced the iteration.
pub(crate) fn flush(
    active_stage: &mut ActiveStage,
    outputs: &mut Vec<ActiveStageOutput>,
    dvc_batch: &mut Option<DvcMessageBatch>,
    pending: &mut PendingLayout,
) -> SessionResult<bool> {
    pending.apply(active_stage);
    // The channel is looked up twice: the tunnel check below borrows the active stage, which a mutable handle to the
    // channel would still hold.
    let Some(channel_id) = active_stage
        .get_dvc::<MonitorConfigChannel>()
        .filter(|dvc| dvc.processor().layout_changed)
        .map(|dvc| dvc.channel_id())
    else {
        return Ok(false);
    };
    let batch_taken = dvc_batch.as_ref().is_some_and(|batch| !batch.messages().is_empty());
    // Only the batch reaches a Soft-Sync tunnel, so a tunneled update waits for an iteration without another batch.
    if batch_taken && active_stage.dvc_tunnel_for_channel(channel_id).is_some() {
        return Ok(false);
    }
    let Some(mut dvc) = active_stage.get_dvc_mut::<MonitorConfigChannel>() else {
        return Ok(false);
    };
    let batch = match dvc
        .processor_mut()
        .layout_update()
        .and_then(|messages| DvcMessageBatch::try_new(channel_id, messages))
    {
        Ok(batch) if !batch.messages().is_empty() => batch,
        Ok(_) => return Ok(false),
        Err(error) => {
            warn!(%error, "Unable to send the monitor configuration");
            return Ok(false);
        }
    };
    if !batch_taken {
        *dvc_batch = Some(batch);
        return Ok(true);
    }
    let frame = active_stage.encode_dvc_messages(batch.into_messages())?;
    outputs.push(ActiveStageOutput::ResponseFrame(frame));
    Ok(false)
}

/// The single desktop of `width` by `height` pixels at the origin; a desktop scale factor of 0 means none was given.
fn desktop_monitor(
    width: u16,
    height: u16,
    physical_size: Option<(u32, u32)>,
    desktop_scale_factor: u32,
    device_scale_factor: Option<u32>,
) -> LayoutMonitor {
    LayoutMonitor {
        left: 0,
        top: 0,
        width: u32::from(width),
        height: u32::from(height),
        physical_size,
        desktop_scale_factor: (desktop_scale_factor != 0).then_some(desktop_scale_factor),
        device_scale_factor,
    }
}

/// The layout the connection starts with: the GCC monitor layout, or the single desktop.
fn initial_layout(connector: &ironrdp_connector::Config) -> Vec<LayoutMonitor> {
    let Some(monitors) = &connector.monitor_layout else {
        return vec![desktop_monitor(
            connector.desktop_size.width,
            connector.desktop_size.height,
            connector.desktop_physical_size,
            connector.desktop_scale_factor,
            connector.device_scale_factor,
        )];
    };
    // The extended data applies only when it has one entry per monitor, as in the GCC block.
    let extended = connector
        .monitor_extended_layout
        .as_ref()
        .map(|extended| extended.extended_monitors_info.as_slice())
        .filter(|extended| extended.len() == monitors.monitors.len());
    monitors
        .monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            let info = extended.and_then(|extended| extended.get(index));
            // The rectangle is inclusive.
            let extent = |low: i32, high: i32| u32::try_from(i64::from(high) - i64::from(low) + 1).unwrap_or_default();
            LayoutMonitor {
                left: monitor.left,
                top: monitor.top,
                width: extent(monitor.left, monitor.right),
                height: extent(monitor.top, monitor.bottom),
                physical_size: info
                    .map(|info| (info.physical_width, info.physical_height))
                    .filter(|&(width, height)| width != 0 && height != 0),
                desktop_scale_factor: info.map(|info| info.desktop_scale_factor).filter(|factor| *factor != 0),
                device_scale_factor: info.map(|info| info.device_scale_factor).filter(|factor| *factor != 0),
            }
        })
        .collect()
}

/// The named pipe channel's processor with the bridge's session-loop side.
struct NamedPipeChannel {
    client: NamedPipeClient,
    bridge: PipeBridgeHandle,
}

impl NamedPipeChannel {
    fn apply(&mut self, event: PipeEvent) -> PduResult<Vec<SvcMessage>> {
        // UNTESTED: an event about an earlier pipe never reaches the processor; the bridge's own tests cover
        // `is_current`, but no client test drives a queued event through this channel. Check this when moving the
        // filter.
        if !self.bridge.is_current(&event) {
            debug!(?event, "Dropping an event about a pipe that is gone");
            return Ok(Vec::new());
        }
        match event {
            PipeEvent::Share {
                name,
                target_process_id,
            } => {
                let name_text = name.as_str().to_owned();
                let (pipe_id, messages) = self.client.share_pipe(name, target_process_id)?;
                debug!(
                    pipe_id = pipe_id.0,
                    name = name_text,
                    "Sharing a local pipe with the session"
                );
                self.bridge.pipe_shared(pipe_id, &name_text);
                Ok(messages)
            }
            PipeEvent::Message { pipe_id, data, .. } => {
                if self.client.negotiated_version().is_none() {
                    return Ok(Vec::new());
                }
                self.client.send_message(pipe_id, data).or_else(|error| {
                    // The pipe went away while the message waited in the queue.
                    debug!(%error, pipe_id = pipe_id.0, "Dropping a message from a local pipe");
                    Ok(Vec::new())
                })
            }
            PipeEvent::Close { pipe_id, .. } => {
                self.bridge.pipe_removed(pipe_id);
                self.client.close_pipe(pipe_id)
            }
            PipeEvent::OpenTimedOut { pipe_id, .. } => {
                if self.client.abandon_pipe(pipe_id) {
                    self.bridge.pipe_removed(pipe_id);
                }
                Ok(Vec::new())
            }
        }
    }
}

impl_as_any!(NamedPipeChannel);

impl DvcProcessor for NamedPipeChannel {
    fn channel_name(&self) -> &str {
        self.client.channel_name()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.client.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.client.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.client.close(channel_id);
    }
}

impl DvcClientProcessor for NamedPipeChannel {}

/// The monitor configuration channel's processor with the layout it describes.
struct MonitorConfigChannel {
    client: MonitorConfigClient,
    state: Arc<Mutex<LayoutState>>,
    /// The configured device scale factor of the single desktop.
    device_scale_factor: Option<u32>,
    /// Whether the layout changed since the last update.
    layout_changed: bool,
}

struct LayoutState {
    layout: Vec<LayoutMonitor>,
    options: DescriptionOptions,
    /// The monitors as the last update described them.
    sent: Vec<MonitorDescription>,
}

impl LayoutState {
    fn describe(&self, version: CapsVersion) -> Vec<MonitorDescription> {
        // Windows App sends the EDID and HDR properties only under the extended capability version.
        let options = if CapsVersion::V1_1 <= version {
            self.options
        } else {
            DescriptionOptions::default()
        };
        ironrdp_rdsext_native::monitors::describe_monitors(
            &self.layout,
            &ironrdp_rdsext_native::monitors::native_monitors(),
            options,
        )
    }
}

impl MonitorConfigChannel {
    fn set_layout(&mut self, layout: Vec<LayoutMonitor>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.layout != layout {
            state.layout = layout;
            // Before initialization, the first full update describes the new layout.
            self.layout_changed = self.client.negotiated_version().is_some();
        }
    }

    /// Encodes the update for a changed layout.
    ///
    /// An update that fails to encode leaves the layout changed, and the client then sends the next one in full.
    fn layout_update(&mut self) -> PduResult<Vec<SvcMessage>> {
        let Some(version) = self.client.negotiated_version() else {
            self.layout_changed = false;
            return Ok(Vec::new());
        };
        let incremental = if self.client.incremental_updates_enabled() {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let current = state.describe(version);
            ironrdp_rdsext_native::monitors::changes(&state.sent, &current).map(|records| (records, current))
        } else {
            None
        };
        let result = match incremental {
            Some((records, current)) => self.client.send_changes(records).inspect(|_| {
                self.state.lock().unwrap_or_else(PoisonError::into_inner).sent = current;
            }),
            // A full update asks the handler for every monitor, which records what it sent.
            None => self.client.send_full_update(),
        };
        self.layout_changed = result.is_err();
        result
    }
}

impl_as_any!(MonitorConfigChannel);

impl DvcProcessor for MonitorConfigChannel {
    fn channel_name(&self) -> &str {
        self.client.channel_name()
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.layout_changed = false;
        self.client.start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.client.process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.client.close(channel_id);
    }
}

impl DvcClientProcessor for MonitorConfigChannel {}

/// Describes the current layout for full updates.
struct LayoutHandler {
    state: Arc<Mutex<LayoutState>>,
}

impl MonitorConfigHandler for LayoutHandler {
    fn monitors(&mut self, version: CapsVersion) -> Vec<MonitorRecord> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let current = state.describe(version);
        let records = ironrdp_rdsext_native::monitors::full_update(&current);
        state.sent = current;
        records
    }

    fn server_configuration_changed(&mut self, payload: &[u8]) {
        debug!(length = payload.len(), "Session host changed its monitor configuration");
    }
}
