//! Client state machine for the monitor configuration dynamic channel.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use ironrdp_core::{decode, impl_as_any};
use ironrdp_dvc::{DvcClientProcessor, DvcMessage, DvcProcessor, encode_dvc_messages};
use ironrdp_pdu::{PduResult, encode_err, pdu_other_err};
use ironrdp_svc::{ChannelFlags, SvcMessage};
use tracing::{debug, warn};

use super::CHANNEL_NAME;
use super::pdu::{CapabilitySet, CapsVersion, MonitorConfigPdu, MonitorRecord, SetMonitorConfigurationPdu};

/// Host side of the channel: describes the client's monitors.
///
/// The processor calls these methods from the session loop, so they must return promptly.
pub trait MonitorConfigHandler: Send {
    /// Returns every client monitor, each as a [`MonitorRecordKind::ADDED`] record, for a full update.
    ///
    /// The processor sends no PDU when the list is empty.
    /// Under [`CapsVersion::V1_1`], Windows App adds EDID and HDR properties only when the matching client options
    /// are on.
    ///
    /// [`MonitorRecordKind::ADDED`]: super::pdu::MonitorRecordKind::ADDED
    fn monitors(&mut self, version: CapsVersion) -> Vec<MonitorRecord>;

    /// The server changed its monitor configuration; `payload` is the notify PDU after its header.
    fn server_configuration_changed(&mut self, payload: &[u8]) {
        let _ = payload;
    }
}

/// Options matching the Windows App connection properties that shape the channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MonitorConfigOptions {
    /// Sends incremental updates when the server confirms [`CapsVersion::V1_1`], like the
    /// `EnableMonitorIncrementalUpdates` property.
    pub incremental_updates: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    AwaitingCaps { channel_id: u32 },
    Initialized { channel_id: u32, version: CapsVersion },
}

/// Client processor for `Microsoft::Windows::RDS::MonitorConfiguration`.
pub struct MonitorConfigClient {
    handler: Box<dyn MonitorConfigHandler>,
    options: MonitorConfigOptions,
    state: State,
    sequence_number: u32,
    /// Whether the next update must be full, as it must until a first update succeeded after initialization.
    needs_full_update: bool,
}

impl core::fmt::Debug for MonitorConfigClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MonitorConfigClient")
            .field("options", &self.options)
            .field("state", &self.state)
            .field("sequence_number", &self.sequence_number)
            .field("needs_full_update", &self.needs_full_update)
            .finish_non_exhaustive()
    }
}

impl MonitorConfigClient {
    pub fn new(options: MonitorConfigOptions, handler: Box<dyn MonitorConfigHandler>) -> Self {
        Self {
            handler,
            options,
            state: State::Closed,
            sequence_number: 0,
            needs_full_update: true,
        }
    }

    /// The capability sets the client advertises, in the order Windows App sends them.
    pub fn advertised_capability_sets() -> Vec<CapabilitySet> {
        vec![
            CapabilitySet::new(CapsVersion::V1),
            CapabilitySet::new(CapsVersion::V1_1),
        ]
    }

    /// Returns the capability set version the server confirmed.
    pub fn negotiated_version(&self) -> Option<CapsVersion> {
        match self.state {
            State::Initialized { version, .. } => Some(version),
            State::Closed | State::AwaitingCaps { .. } => None,
        }
    }

    /// Returns whether updates may be incremental: the server confirmed [`CapsVersion::V1_1`] and the option is on.
    pub fn incremental_updates_enabled(&self) -> bool {
        self.options.incremental_updates
            && self
                .negotiated_version()
                .is_some_and(|version| CapsVersion::V1_1 <= version)
    }

    /// Encodes a full update, as Windows App sends when the local display configuration changes.
    pub fn send_full_update(&mut self) -> PduResult<Vec<SvcMessage>> {
        let channel_id = self.initialized_channel_id("MonitorConfigClient::send_full_update")?;
        let message = self.full_update();
        self.encode(channel_id, message)
    }

    /// Encodes the changes since the previous update, as Windows App sends when its window size changes.
    ///
    /// Sends a full update instead while incremental updates are disabled or before a first update.
    pub fn send_changes(&mut self, records: Vec<MonitorRecord>) -> PduResult<Vec<SvcMessage>> {
        let channel_id = self.initialized_channel_id("MonitorConfigClient::send_changes")?;

        let message = if self.incremental_updates_enabled() && !self.needs_full_update {
            self.update(true, records)
        } else {
            self.full_update()
        };
        self.encode(channel_id, message)
    }

    /// Encodes an update for the channel.
    ///
    /// An update that fails to encode leaves what the server last received unknown, so the next one describes every
    /// monitor.
    ///
    /// UNTESTED: encoding a monitor update does not fail in practice, so no test reaches the full retry.
    fn encode(&mut self, channel_id: u32, message: Option<DvcMessage>) -> PduResult<Vec<SvcMessage>> {
        let sends = message.is_some();
        let encoded = encode_dvc_messages(channel_id, message.into_iter().collect(), ChannelFlags::empty())
            .map_err(|error| encode_err!(error));
        if sends {
            self.needs_full_update = encoded.is_err();
        }
        encoded
    }

    fn initialized_channel_id(&self, context: &'static str) -> PduResult<u32> {
        match self.state {
            State::Initialized { channel_id, .. } => Ok(channel_id),
            State::Closed | State::AwaitingCaps { .. } => Err(pdu_other_err!(
                context,
                "monitor configuration channel is not initialized"
            )),
        }
    }

    fn full_update(&mut self) -> Option<DvcMessage> {
        let State::Initialized { version, .. } = self.state else {
            return None;
        };
        let records = self.handler.monitors(version);
        self.update(false, records)
    }

    /// Builds a set monitor configuration PDU, or nothing when there are no records.
    fn update(&mut self, incremental: bool, records: Vec<MonitorRecord>) -> Option<DvcMessage> {
        if records.is_empty() {
            debug!("No monitors to send, skipping the monitor configuration PDU");
            return None;
        }

        // UNTESTED: the sequence number wrapping past u32::MAX.
        self.sequence_number = self.sequence_number.wrapping_add(1);
        debug!(
            sequence_number = self.sequence_number,
            incremental,
            monitors = records.len(),
            "Sending monitor configuration"
        );

        Some(Box::new(MonitorConfigPdu::SetMonitorConfiguration(
            SetMonitorConfigurationPdu {
                sequence_number: self.sequence_number,
                incremental,
                records,
            },
        )))
    }

    fn handle_caps_confirm(&mut self, capability_set: &CapabilitySet) -> Vec<DvcMessage> {
        let State::AwaitingCaps { channel_id } = self.state else {
            warn!(?self.state, "Ignoring a monitor configuration caps confirm in an unexpected state");
            return Vec::new();
        };

        // Windows App accepts the confirm when it names an advertised version at least as long as the advertised set.
        // The advertised sets carry no data, so every confirmed set is long enough.
        if !matches!(capability_set.version, CapsVersion::V1 | CapsVersion::V1_1) {
            // Windows App fails the PDU and keeps waiting for a confirm it can accept.
            warn!(
                version = capability_set.version.0,
                "Server confirmed a monitor configuration capability set the client did not advertise"
            );
            return Vec::new();
        }

        let version = capability_set.version;
        debug!(version = version.0, "Monitor configuration caps negotiation complete");
        self.state = State::Initialized { channel_id, version };
        // The DRDYNVC layer encodes the reply, so a full update that it fails to send is not retried.
        let message = self.full_update();
        self.needs_full_update = message.is_none();
        message.into_iter().collect()
    }
}

impl_as_any!(MonitorConfigClient);

impl DvcProcessor for MonitorConfigClient {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.state = State::AwaitingCaps { channel_id };
        // UNTESTED: a reopened channel starts the sequence again from 1.
        self.sequence_number = 0;
        self.needs_full_update = true;
        debug!(channel_id, "Monitor configuration channel started");
        Ok(vec![Box::new(MonitorConfigPdu::CapsAdvertise {
            capability_sets: Self::advertised_capability_sets(),
        })])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu: MonitorConfigPdu = match decode(payload) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring malformed or unknown monitor configuration PDU");
                return Ok(Vec::new());
            }
        };

        match pdu {
            MonitorConfigPdu::CapsConfirm { capability_set } => Ok(self.handle_caps_confirm(&capability_set)),
            MonitorConfigPdu::NotifyMonitorConfiguration { payload } => {
                if matches!(self.state, State::Initialized { .. }) {
                    debug!("Server changed its monitor configuration");
                    self.handler.server_configuration_changed(&payload);
                } else {
                    warn!("Ignoring a monitor configuration notification before initialization");
                }
                Ok(Vec::new())
            }
            MonitorConfigPdu::RequestMonitorConfiguration { .. } => {
                if matches!(self.state, State::Initialized { .. }) {
                    debug!("Server requested a monitor configuration update");
                    Ok(self.full_update().into_iter().collect())
                } else {
                    warn!("Ignoring a monitor configuration request before initialization");
                    Ok(Vec::new())
                }
            }
            MonitorConfigPdu::CapsAdvertise { .. } | MonitorConfigPdu::SetMonitorConfiguration(_) => {
                warn!("Ignoring a client-originated monitor configuration PDU received from the server");
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        self.state = State::Closed;
        debug!("Monitor configuration channel closed");
    }
}

impl DvcClientProcessor for MonitorConfigClient {}
