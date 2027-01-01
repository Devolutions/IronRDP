use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use core::fmt;

use ironrdp_core::{Decode as _, ReadCursor, impl_as_any};
use ironrdp_dvc::pdu::CreationStatus;
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::{PduResult, decode_err, pdu_other_err};
use ironrdp_svc::{CompressionCondition, SvcMessage, SvcProcessor, SvcProcessorMessages, SvcServerProcessor};
use tracing::{debug, error, trace, warn};

use crate::client::DVC_CHANNEL_NAME;
use crate::pdu::{self, ClientAudioFormatPdu, QualityMode};

pub type RdpsndSvcMessages = SvcProcessorMessages<RdpsndServer>;

pub trait RdpsndError: core::error::Error + Send + Sync + 'static {}

impl<T> RdpsndError for T where T: core::error::Error + Send + Sync + 'static {}

/// Message sent by the event loop.
#[derive(Debug)]
pub enum RdpsndServerMessage {
    /// Wave data in the format [`RdpsndServerHandler::choose_format`] returned, with timestamp.
    Wave(Vec<u8>, u32),
    /// Wave data in another format from the `common` list of [`RdpsndServerHandler::choose_format`].
    ///
    /// The WaveInfo PDU (MS-RDPEA [2.2.3.3]) and the Wave2 PDU ([2.2.3.10]) each name the format of their own data.
    /// So a handler can change it between two waves, for example to send less on a slow link.
    /// A wave in a format the connected client didn't accept, such as one kept from an earlier connection, is dropped.
    ///
    /// [2.2.3.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/c53cd81c-0d7f-4e68-8b95-1c1da68dbaac
    /// [2.2.3.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/25cebccb-d679-4302-8dd0-df7fb9a4f9b5
    WaveInFormat {
        format: NegotiatedFormat,
        data: Vec<u8>,
        ts: u32,
    },
    SetVolume {
        left: u16,
        right: u16,
    },
    Close,
    /// Failure received from the OS event loop.
    ///
    /// Implementation should log/display this error.
    Error(Box<dyn RdpsndError>),
}

impl RdpsndServerMessage {
    /// Whether this message carries wave data, in whichever format.
    pub fn is_wave(&self) -> bool {
        matches!(self, Self::Wave(..) | Self::WaveInFormat { .. })
    }
}

/// A server-offered audio format that the client also advertised support for,
/// paired with the `wFormatNo` the client expects for it on the wire.
///
/// The crate computes the set of these — the intersection of the server's
/// [`get_formats`] and the client's accepted formats — and hands it to
/// [`RdpsndServerHandler::choose_format`], which returns the one to stream.
///
/// `wformat_no` is intentionally private and there is no public constructor:
/// a handler can neither build nor mutate a `NegotiatedFormat`, so the index
/// stamped onto every Wave/Wave2 PDU is always a valid position in the
/// client's own format list. This makes it impossible to emit an out-of-range
/// `wFormatNo` (which a compliant client rejects, silently dropping all audio
/// — the classic footgun of the old index-returning API).
///
/// [`get_formats`]: RdpsndServerHandler::get_formats
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedFormat {
    /// The negotiated audio format (common to server and client).
    format: pdu::AudioFormat,
    /// Position of `format` in the client's Client Audio Formats list — the
    /// `wFormatNo` the client resolves each wave against. Crate-owned.
    wformat_no: u16,
}

impl NegotiatedFormat {
    /// The negotiated audio format — common to both server and client, and the
    /// one the returned wave data should match.
    pub fn format(&self) -> &pdu::AudioFormat {
        &self.format
    }

    /// Test-only accessor for the crate-private `wformat_no`, exposed for the
    /// integration testsuite behind the private `__test` feature. Not a stable API.
    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub fn wformat_no(&self) -> u16 {
        self.wformat_no
    }
}

/// Log rendering of one format: tag, rate, channels, bits and block alignment.
struct FormatSummary<'a>(&'a pdu::AudioFormat);

impl fmt::Display for FormatSummary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let format = self.0;
        write!(
            f,
            "{} {}Hz {}ch {}bit align={}",
            format.format, format.n_samples_per_sec, format.n_channels, format.bits_per_sample, format.n_block_align
        )
    }
}

/// Log rendering of a format list. Each entry carries its position, which for
/// the client's list is the `wFormatNo` waves are sent under.
struct FormatList<'a>(&'a [pdu::AudioFormat]);

impl fmt::Display for FormatList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, format) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "[{index}] {}", FormatSummary(format))?;
        }
        Ok(())
    }
}

/// Where the wave last sent under a block number stands.
///
/// MS-RDPEA 2.2.3.8 describes one Wave Confirm per wave, sent once the data
/// is both received and played. Windows clients and xfreerdp3 both send two:
/// one on receipt that echoes the wave's timestamp, and a later one for the
/// same block whose timestamp is further on. Both are tracked so the second
/// is recognized, and reports the hold time, instead of reading as unmatched.
#[derive(Clone, Copy)]
enum BlockState {
    Free,
    /// Sent with this `wTimeStamp`, no confirm yet.
    Sent(u16),
    /// Sent with this `wTimeStamp` and confirmed once.
    Confirmed(u16),
}

/// What a Wave Confirm turned out to be.
#[cfg_attr(feature = "__test", visibility::make(pub))]
#[derive(Debug, PartialEq)]
enum ConfirmKind {
    /// The first confirm for a sent wave, carrying its send timestamp.
    First(u16),
    /// The second confirm for a wave, carrying its send timestamp.
    Second(u16),
    /// No wave under this block number is awaiting a confirm.
    Unmatched,
    /// A confirm for an earlier wave whose block number has since been
    /// reused: Its timestamp precedes the send timestamp of the wave now
    /// under that number.
    Stale,
}

/// Per block number, the wave last sent under it and how far it has been
/// confirmed.
///
/// The block number is only eight bits, so a slot is reused every 256 waves.
/// A confirm's `wTimeStamp` is the wave's own timestamp plus the time the
/// client held it (MS-RDPEA 3.2.5.2.1.6), so a confirm whose timestamp
/// precedes the slot's send timestamp cannot belong to the wave now in that
/// slot and is reported as stale. A late confirm whose timestamp happens to
/// fall after the newer send cannot be told apart from that wave's own, so
/// the classification is exact only while fewer than 256 waves are sent
/// within the client's confirm delay.
#[cfg_attr(feature = "__test", visibility::make(pub))]
struct SentBlocks([BlockState; 256]);

impl Default for SentBlocks {
    fn default() -> Self {
        Self([BlockState::Free; 256])
    }
}

impl SentBlocks {
    /// Records a wave sent under `block_no`, returning the timestamp of an
    /// earlier wave under the same number that was never confirmed at all.
    /// One confirmed once is fine: A client may send only the one confirm
    /// the specification describes.
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    fn record(&mut self, block_no: u8, timestamp: u16) -> Option<u16> {
        match core::mem::replace(&mut self.0[usize::from(block_no)], BlockState::Sent(timestamp)) {
            BlockState::Sent(unconfirmed) => Some(unconfirmed),
            BlockState::Free | BlockState::Confirmed(_) => None,
        }
    }

    /// Classifies a Wave Confirm for `block_no` carrying `timestamp`.
    #[cfg_attr(feature = "__test", visibility::make(pub))]
    fn confirm(&mut self, block_no: u8, timestamp: u16) -> ConfirmKind {
        let slot = &mut self.0[usize::from(block_no)];
        match *slot {
            // A negative wrapping difference: the confirm predates this send.
            BlockState::Sent(sent) | BlockState::Confirmed(sent) if timestamp.wrapping_sub(sent) & 0x8000 != 0 => {
                ConfirmKind::Stale
            }
            BlockState::Sent(timestamp) => {
                *slot = BlockState::Confirmed(timestamp);
                ConfirmKind::First(timestamp)
            }
            BlockState::Confirmed(timestamp) => {
                *slot = BlockState::Free;
                ConfirmKind::Second(timestamp)
            }
            BlockState::Free => ConfirmKind::Unmatched,
        }
    }

    fn unconfirmed(&self) -> usize {
        self.0
            .iter()
            .filter(|state| matches!(state, BlockState::Sent(_)))
            .count()
    }
}

impl fmt::Debug for SentBlocks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SentBlocks")
            .field("unconfirmed", &self.unconfirmed())
            .finish()
    }
}

/// Stream counters, logged when the stream ends.
#[cfg_attr(feature = "__test", visibility::make(pub))]
#[derive(Debug, Default, Clone)]
struct StreamStats {
    pub waves_sent: u64,
    pub bytes_sent: u64,
    pub confirms: u64,
    /// Confirms that were the second one for their wave (see [`BlockState`]).
    pub second_confirms: u64,
    /// Confirms for a block with no wave awaiting one: a third confirm, or a
    /// block the server never sent.
    pub unmatched_confirms: u64,
    /// Waves whose block number came round again before any confirm arrived.
    pub never_confirmed: u64,
    /// Confirms for an earlier wave whose block number had already been reused.
    pub stale_confirms: u64,
}

/// Handler for the server side of the Audio Output Virtual Channel (`RDPSND` or `AUDIO_PLAYBACK_DVC`).
///
/// Implementations supply the list of audio formats the server offers, choose
/// which negotiated format to use once the client replies, and produce the
/// audio waves to stream (via [`RdpsndServer::wave`]).
pub trait RdpsndServerHandler: Send + fmt::Debug {
    /// The audio formats the server advertises in the Server Audio Formats and
    /// Version PDU (MS-RDPEA 2.2.2.1).
    fn get_formats(&self) -> &[pdu::AudioFormat];

    /// Select which format to stream, once the client has replied with the
    /// formats it accepts.
    ///
    /// `common` is the set of formats from [`get_formats`] that the client also
    /// advertised, in the server's preference order; each carries the
    /// `wFormatNo` the client expects, so the crate — not the handler — owns
    /// the index arithmetic and the MS-RDPEA rule that `wFormatNo` addresses
    /// the *client's* list. `common` is never empty: when server and client
    /// share no format, this method is not called and no audio is streamed.
    ///
    /// Return the [`NegotiatedFormat`] to stream (a reference borrowed from
    /// `common`), or [`None`] to decline. Returning a borrow from `common`
    /// — rather than an index or a constructed value — makes it impossible to
    /// pick a format the client did not accept or to produce an invalid
    /// `wFormatNo`. This is a pure selection step: any encoder/producer setup
    /// belongs in [`start`], which the crate calls next with the chosen format.
    ///
    /// To change the format later, keep clones of entries of `common` for [`RdpsndServerMessage::WaveInFormat`].
    ///
    /// [`get_formats`]: RdpsndServerHandler::get_formats
    /// [`start`]: RdpsndServerHandler::start
    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat>;

    /// Begin streaming with the `format` just selected by [`choose_format`].
    ///
    /// Called once per session, immediately after a successful
    /// [`choose_format`]. This is the lifecycle hook: initialize encoder state,
    /// spawn the producer, etc. Waves are then emitted via [`RdpsndServer::wave`].
    ///
    /// Return `Err` if initialization fails (e.g. the encoder can't be created).
    /// The crate then **declines the negotiated format** — exactly as if
    /// [`choose_format`] had returned [`None`] — rather than leaving the channel
    /// "negotiated" but silently producing no audio. The error is logged by the
    /// crate.
    ///
    /// [`choose_format`]: RdpsndServerHandler::choose_format
    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>>;

    /// Called when the audio stream is torn down (e.g. the client closed the
    /// channel or the session ended).
    fn stop(&mut self);

    /// Called for every Wave Confirm PDU the client sends.
    ///
    /// `timestamp` answers the `wTimeStamp` the server put on the wave with
    /// this `block_no`. It is not an echo: [\[MS-RDPEA\] 2.2.3.8] sets it to
    /// that value *plus* the milliseconds between receiving the complete wave
    /// and sending the confirm, so the difference from the wave's own
    /// timestamp is the time the client held the data, not a round trip.
    ///
    /// One block may be confirmed more than once, with different timestamps.
    /// The default implementation ignores it.
    ///
    /// [\[MS-RDPEA\] 2.2.3.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/1c67d6d0-4e8b-4e1a-9d3a-cd0d6f0d1c5f
    fn wave_confirm(&mut self, block_no: u8, timestamp: u16) {
        let _ = (block_no, timestamp);
    }

    /// Reports the current count of tracked waves still awaiting their first timestamp-valid [\[MS-RDPEA\] 2.2.3.8] Client Audio Confirm PDU (`SNDWAV_CONFIRM`).
    ///
    /// Because `cBlockNo` is 8-bit (`0..=255`), the server tracks at most 256 in-flight waves and a wraparound send overwrites its slot's prior entry, leaving the tracked count unchanged when that slot was still unconfirmed.
    /// A late confirm from an overwritten generation whose timestamp falls at or after the newer send cannot be distinguished from the newer wave's own confirm, so `unconfirmed` is exact only while fewer than 256 waves are sent within the client's confirm delay.
    ///
    /// [\[MS-RDPEA\] 2.2.3.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/1c67d6d0-4e8b-4e1a-9d3a-cd0d6f0d1c5f
    fn unconfirmed_waves_changed(&mut self, unconfirmed: usize) {
        let _ = unconfirmed;
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum RdpsndState {
    Start,
    WaitingForClientFormats,
    WaitingForQualityMode,
    WaitingForTrainingConfirm,
    Ready,
    Stop,
}

/// Virtual channel that carries the server's audio output.
///
/// [MS-RDPEA] 2.1 "Transport" names the channels, and Windows servers try the dynamic channel before the static one ([MS-RDPEA] 3.1.3 "Initialization", product behavior note 11).
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RdpsndTransport {
    /// The `RDPSND` static virtual channel.
    #[default]
    Static,
    /// The `AUDIO_PLAYBACK_DVC` dynamic virtual channel, or the `RDPSND` static virtual channel when the client declines the dynamic one.
    Dynamic,
}

/// Channel a negotiation runs on.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Carrier {
    Static,
    Dynamic,
}

/// Where `AUDIO_PLAYBACK_DVC` stands, when the server offers it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum DvcState {
    /// Offered, and the client has not answered yet.
    Offered,
    Opened,
    /// Declined by the client, or unavailable because it did not join `DRDYNVC`.
    Declined,
    /// Closed by the client after it was opened.
    Closed,
}

/// One PDU the server sends, on either channel.
enum ServerOutput {
    Pdu(pdu::ServerAudioOutputPdu<'static>),
    /// The bare Wave PDU that follows a WaveInfo PDU.
    WaveData(pdu::WaveDataPdu),
}

impl From<ServerOutput> for SvcMessage {
    fn from(output: ServerOutput) -> Self {
        match output {
            ServerOutput::Pdu(pdu) => pdu.into(),
            ServerOutput::WaveData(pdu) => pdu.into(),
        }
    }
}

impl From<ServerOutput> for DvcMessage {
    fn from(output: ServerOutput) -> Self {
        match output {
            ServerOutput::Pdu(pdu) => Box::new(pdu),
            ServerOutput::WaveData(pdu) => Box::new(pdu),
        }
    }
}

fn svc_messages(outputs: Vec<ServerOutput>) -> RdpsndSvcMessages {
    RdpsndSvcMessages::new(outputs.into_iter().map(SvcMessage::from).collect())
}

fn dvc_messages(outputs: Vec<ServerOutput>) -> Vec<DvcMessage> {
    outputs.into_iter().map(DvcMessage::from).collect()
}

/// Audio output server protocol state, independent of the channel that carries it.
#[derive(Debug)]
struct AudioOutputServer {
    handler: Box<dyn RdpsndServerHandler>,
    state: RdpsndState,
    client_format: Option<ClientAudioFormatPdu>,
    quality_mode: Option<QualityMode>,
    block_no: u8,
    format_no: Option<u16>,
    sent_blocks: SentBlocks,
    stats: StreamStats,
    /// Channel the negotiation runs on, once one has started.
    carrier: Option<Carrier>,
    /// `None` when the server offers no dynamic channel.
    dvc: Option<DvcState>,
    /// The static channel was started while the dynamic channel was on offer, and waits for the client's answer.
    static_deferred: bool,
    /// The handler was told the stream ended.
    stopped: bool,
    /// A wave was dropped for its format since the negotiation began, and the warning about it was logged.
    unaccepted_format_reported: bool,
}

impl AudioOutputServer {
    fn new(handler: Box<dyn RdpsndServerHandler>, dvc: Option<DvcState>) -> Self {
        Self {
            handler,
            state: RdpsndState::Start,
            client_format: None,
            quality_mode: None,
            format_no: None,
            block_no: 0,
            sent_blocks: SentBlocks::default(),
            stats: StreamStats::default(),
            carrier: None,
            dvc,
            static_deferred: false,
            stopped: false,
            unaccepted_format_reported: false,
        }
    }

    fn version(&self) -> PduResult<pdu::Version> {
        let client_format = self
            .client_format
            .as_ref()
            .ok_or_else(|| pdu_other_err!("invalid state, client format not yet received"))?;

        Ok(client_format.version)
    }

    fn flags(&self) -> PduResult<pdu::AudioFormatFlags> {
        let client_format = self
            .client_format
            .as_ref()
            .ok_or_else(|| pdu_other_err!("invalid state, client format not yet received"))?;

        Ok(client_format.flags)
    }

    /// Rejects sending on `carrier` unless the negotiation runs on it, so the other channel's stream keeps its block numbers.
    fn ensure_carrier(&self, carrier: Carrier) -> PduResult<()> {
        if self.carrier != Some(carrier) {
            return Err(pdu_other_err!(
                "invalid state, the negotiation does not run on this channel"
            ));
        }
        Ok(())
    }

    fn is_ready_on(&self, carrier: Carrier) -> bool {
        self.carrier == Some(carrier) && self.state == RdpsndState::Ready && self.format_no.is_some()
    }

    /// Opens the exchange on `carrier` with the Server Audio Formats and Version PDU ([MS-RDPEA] 3.3.5.1.1.1 "Sending a Server Audio Formats and Version PDU").
    ///
    /// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
    fn begin(&mut self, carrier: Carrier) -> Vec<ServerOutput> {
        if self.state != RdpsndState::Start {
            error!(state = ?self.state, "Attempted to start rdpsnd channel in invalid state");
        }

        let formats = self.handler.get_formats();
        debug!(
            ?carrier,
            count = formats.len(),
            formats = %FormatList(formats),
            "Sending server audio formats"
        );
        let pdu = pdu::ServerAudioOutputPdu::AudioFormat(pdu::ServerAudioFormatPdu {
            version: pdu::Version::V8,
            formats: formats.into(),
        });

        self.carrier = Some(carrier);
        self.stopped = false;
        self.unaccepted_format_reported = false;
        self.client_format = None;
        self.quality_mode = None;
        self.format_no = None;
        self.state = RdpsndState::WaitingForClientFormats;
        vec![ServerOutput::Pdu(pdu)]
    }

    /// Ends the stream, telling the handler once.
    fn stop(&mut self) {
        self.state = RdpsndState::Stop;
        self.format_no = None;
        if self.stopped {
            return;
        }
        self.stopped = true;
        if self.stats.waves_sent > 0 {
            debug!(stats = ?self.stats, "RDPSND stream ended");
        }
        self.handler.stop();
    }

    fn training_pdu() -> Vec<ServerOutput> {
        let pdu = pdu::TrainingPdu {
            timestamp: 4231, // a random number
            data: vec![],
        };
        debug!(timestamp = pdu.timestamp, "Sending RDPSND training PDU");
        vec![ServerOutput::Pdu(pdu::ServerAudioOutputPdu::Training(pdu))]
    }

    /// Whether the client of this negotiation listed `format` where its `wFormatNo` points.
    ///
    /// A [`NegotiatedFormat`] kept from an earlier connection can point elsewhere in this client's list.
    fn accepts(&self, format: &NegotiatedFormat) -> bool {
        self.client_format
            .as_ref()
            .and_then(|client| client.formats.get(usize::from(format.wformat_no)))
            .is_some_and(|listed| listed.matches_for_negotiation(&format.format))
    }

    /// Sends `data` in the format chosen at the start.
    fn wave(&mut self, carrier: Carrier, data: Vec<u8>, ts: u32) -> PduResult<Vec<ServerOutput>> {
        self.ensure_carrier(carrier)?;
        let version = self.version()?;
        let format_no = self
            .format_no
            .ok_or_else(|| pdu_other_err!("invalid state - no format"))?;
        self.send_wave(version, format_no, data, ts)
    }

    /// Sends `data` in `format`.
    ///
    /// Returns `None`, and sends nothing, when the client of this negotiation did not accept `format`.
    fn wave_in_format(
        &mut self,
        carrier: Carrier,
        format: &NegotiatedFormat,
        data: Vec<u8>,
        ts: u32,
    ) -> PduResult<Option<Vec<ServerOutput>>> {
        self.ensure_carrier(carrier)?;
        let version = self.version()?;
        if self.format_no.is_none() {
            return Err(pdu_other_err!("invalid state - no format"));
        }
        if !self.accepts(format) {
            // A source sends many waves a second, so only the first one dropped in a negotiation is reported.
            // UNTESTED: The warning is logged once per negotiation, which no test checks because none reads the log.
            // Logged per wave it would flood the log.
            // Without the reset in `begin`, a later negotiation would drop its waves unreported.
            // When changing this, read the log of two negotiations that each drop several waves.
            if !self.unaccepted_format_reported {
                self.unaccepted_format_reported = true;
                warn!(
                    format = ?format.format,
                    format_no = format.wformat_no,
                    "Dropping waves in a format the client did not accept"
                );
            }
            return Ok(None);
        }
        self.send_wave(version, format.wformat_no, data, ts).map(Some)
    }

    fn send_wave(
        &mut self,
        version: pdu::Version,
        format_no: u16,
        data: Vec<u8>,
        ts: u32,
    ) -> PduResult<Vec<ServerOutput>> {
        // The client answers wTimeStamp in the Wave Confirm PDU, offset by how
        // long it held the data, so sending zero leaves that measurement no
        // reference to be relative to. Carry the low bits of the same capture
        // time the 32-bit dwAudioTimeStamp gets, so both fields describe one
        // instant.
        let [timestamp_lo, timestamp_hi, _, _] = ts.to_le_bytes();
        let wire_timestamp = u16::from_le_bytes([timestamp_lo, timestamp_hi]);
        let data_len = data.len();

        // The server doesn't wait for wave confirm, apparently FreeRDP neither.
        let msg = if version >= pdu::Version::V8 {
            let pdu = pdu::Wave2Pdu {
                block_no: self.block_no,
                timestamp: wire_timestamp,
                audio_timestamp: ts,
                format_no,
                data: data.into(),
            };
            vec![ServerOutput::Pdu(pdu::ServerAudioOutputPdu::Wave2(pdu))]
        } else {
            // Pre-v8: WaveInfo PDU (§2.2.3.3), then a bare Wave payload (§2.2.3.4).
            // MS-RDPEA 2.2.3.3 sends WaveInfo on static channels only, and a negotiation below version 8 on AUDIO_PLAYBACK_DVC falls back to RDPSND, so this pair never goes out on the dynamic channel.
            if data.len() < usize::from(pdu::WavePdu::MIN_AUDIO_LENGTH) {
                return Err(pdu_other_err!("wave data shorter than WaveInfo Data prefix"));
            }
            // BodySize = 8 + audio_length must fit in the 16-bit RDPSND header field.
            if data.len() > usize::from(pdu::WavePdu::MAX_AUDIO_LENGTH) {
                return Err(pdu_other_err!("wave data too large for WaveInfo BodySize"));
            }
            let audio_length = u16::try_from(data.len()).map_err(|_| pdu_other_err!("wave data too large"))?;
            let mut data_prefix = [0u8; 4];
            data_prefix.copy_from_slice(&data[..4]);
            let info = pdu::WavePdu {
                block_no: self.block_no,
                format_no,
                timestamp: wire_timestamp,
                data_prefix,
                audio_length,
            };
            let wave_data = pdu::WaveDataPdu {
                data: data[4..].to_vec(),
            };
            vec![
                ServerOutput::Pdu(pdu::ServerAudioOutputPdu::Wave(info)),
                ServerOutput::WaveData(wave_data),
            ]
        };

        let unconfirmed_changed = if let Some(sent_timestamp) = self.sent_blocks.record(self.block_no, wire_timestamp) {
            self.stats.never_confirmed += 1;
            trace!(
                block_no = self.block_no,
                sent_timestamp, "Reusing the block number of a wave the client never confirmed"
            );
            false
        } else {
            true
        };
        self.stats.waves_sent += 1;
        self.stats.bytes_sent += u64::try_from(data_len).unwrap_or(u64::MAX);
        if unconfirmed_changed {
            self.handler.unconfirmed_waves_changed(self.sent_blocks.unconfirmed());
        }
        trace!(
            block_no = self.block_no,
            format_no,
            audio_timestamp = ts,
            len = data_len,
            "Sending RDPSND wave"
        );

        self.block_no = self.block_no.overflowing_add(1).0;

        Ok(msg)
    }

    fn set_volume(&mut self, carrier: Carrier, volume_left: u16, volume_right: u16) -> PduResult<Vec<ServerOutput>> {
        self.ensure_carrier(carrier)?;
        if !self.flags()?.contains(pdu::AudioFormatFlags::VOLUME) {
            return Err(pdu_other_err!("client doesn't support volume"));
        }
        let pdu = pdu::VolumePdu {
            volume_left,
            volume_right,
        };
        debug!(volume_left, volume_right, "Sending RDPSND volume");
        Ok(vec![ServerOutput::Pdu(pdu::ServerAudioOutputPdu::Volume(pdu))])
    }

    fn close(&self, carrier: Carrier) -> PduResult<Vec<ServerOutput>> {
        self.ensure_carrier(carrier)?;
        debug!("Sending RDPSND close");
        Ok(vec![ServerOutput::Pdu(pdu::ServerAudioOutputPdu::Close)])
    }

    /// Processes one PDU received on the channel the negotiation runs on.
    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<ServerOutput>> {
        let pdu = pdu::ClientAudioOutputPdu::decode(&mut ReadCursor::new(payload)).map_err(|e| decode_err!(e))?;
        let msg = match self.state {
            RdpsndState::WaitingForClientFormats => {
                let pdu::ClientAudioOutputPdu::AudioFormat(af) = pdu else {
                    error!(?pdu, "Expected the client audio formats; stopping the RDPSND channel");
                    self.state = RdpsndState::Stop;
                    return Ok(vec![]);
                };
                debug!(
                    version = ?af.version,
                    flags = ?af.flags,
                    volume_left = af.volume_left,
                    volume_right = af.volume_right,
                    pitch = af.pitch,
                    dgram_port = af.dgram_port,
                    count = af.formats.len(),
                    formats = %FormatList(&af.formats),
                    "Received client audio formats"
                );
                // MS-RDPEA 2.2.2.2: without TSSNDCAPS_ALIVE the client does not
                // consume audio, whatever format ends up negotiated.
                if !af.flags.contains(pdu::AudioFormatFlags::ALIVE) {
                    warn!(flags = ?af.flags, "Client audio formats lack the ALIVE flag; the client may play nothing");
                }
                // Below version 8 the client receives audio only in WaveInfo and Wave PDUs, and MS-RDPEA 2.2.3.3 sends
                // WaveInfo on static channels only, so the negotiation moves to RDPSND before training.
                if self.carrier == Some(Carrier::Dynamic) && af.version < pdu::Version::V8 {
                    warn!(
                        version = ?af.version,
                        "Client negotiated below version 8 on AUDIO_PLAYBACK_DVC; falling back to RDPSND"
                    );
                    self.carrier = None;
                    self.dvc = Some(DvcState::Declined);
                    self.state = RdpsndState::Start;
                    return Ok(vec![]);
                }
                self.client_format = Some(af);
                if self.version()? >= pdu::Version::V6 {
                    self.state = RdpsndState::WaitingForQualityMode;
                    vec![]
                } else {
                    self.state = RdpsndState::WaitingForTrainingConfirm;
                    Self::training_pdu()
                }
            }
            RdpsndState::WaitingForQualityMode => {
                let pdu::ClientAudioOutputPdu::QualityMode(pdu) = pdu else {
                    error!(?pdu, "Expected the client quality mode; stopping the RDPSND channel");
                    self.state = RdpsndState::Stop;
                    return Ok(vec![]);
                };
                debug!(quality_mode = ?pdu.quality_mode, "Received client quality mode");
                self.quality_mode = Some(pdu.quality_mode);
                self.state = RdpsndState::WaitingForTrainingConfirm;
                Self::training_pdu()
            }
            RdpsndState::WaitingForTrainingConfirm => {
                let pdu::ClientAudioOutputPdu::TrainingConfirm(training_confirm) = pdu else {
                    error!(
                        ?pdu,
                        "Expected the client training confirm; stopping the RDPSND channel"
                    );
                    self.state = RdpsndState::Stop;
                    return Ok(vec![]);
                };
                debug!(
                    timestamp = training_confirm.timestamp,
                    pack_size = training_confirm.pack_size,
                    "Received RDPSND training confirm"
                );
                let client_format = self.client_format.as_ref().expect("available in this state");
                // Formats common to server and client, in the server's
                // preference order, each tagged with its wFormatNo (its
                // position in the *client's* list). Keeping this in the crate
                // means the handler never does index arithmetic and can't emit
                // an out-of-range wFormatNo.
                let common = negotiate_formats(self.handler.get_formats(), &client_format.formats);
                self.state = RdpsndState::Ready;
                if common.is_empty() {
                    debug!(
                        server_formats = self.handler.get_formats().len(),
                        client_formats = client_format.formats.len(),
                        "No audio format in common with the client; audio disabled"
                    );
                } else if let Some(chosen) = self.handler.choose_format(&common) {
                    // `chosen` borrows `common` (a local), not `self`, so the
                    // handler is free to borrow `&mut self` again for `start`.
                    let wformat_no = chosen.wformat_no;
                    debug!(
                        wformat_no,
                        format = %FormatSummary(chosen.format()),
                        common = common.len(),
                        "Audio format chosen"
                    );
                    // Commit the index BEFORE the `start` lifecycle hook: if `start`
                    // spawns a producer that emits a wave immediately, `wave()` must
                    // already see a valid `format_no` rather than racing an unset one.
                    self.format_no = Some(wformat_no);
                    if let Err(e) = self.handler.start(chosen) {
                        // Initialization failed (e.g. the encoder couldn't be
                        // created). Roll back to a cleanly *declined* state — the
                        // same outcome as `choose_format` returning `None` — instead
                        // of leaving the channel "negotiated" but silently producing
                        // no audio.
                        error!(error = %e, "rdpsnd handler failed to start; declining the negotiated format");
                        self.format_no = None;
                    }
                } else {
                    debug!(
                        common = common.len(),
                        "Handler declined every common audio format; audio disabled"
                    );
                }
                vec![]
            }
            RdpsndState::Ready => {
                if let pdu::ClientAudioOutputPdu::WaveConfirm(c) = pdu {
                    self.stats.confirms += 1;
                    match self.sent_blocks.confirm(c.block_no, c.timestamp) {
                        ConfirmKind::First(sent_timestamp) => {
                            self.handler.unconfirmed_waves_changed(self.sent_blocks.unconfirmed());
                            trace!(
                                block_no = c.block_no,
                                timestamp = c.timestamp,
                                held_ms = c.timestamp.wrapping_sub(sent_timestamp),
                                "Received RDPSND wave confirm"
                            );
                        }
                        ConfirmKind::Second(sent_timestamp) => {
                            self.stats.second_confirms += 1;
                            trace!(
                                block_no = c.block_no,
                                timestamp = c.timestamp,
                                held_ms = c.timestamp.wrapping_sub(sent_timestamp),
                                "Received second RDPSND wave confirm"
                            );
                        }
                        ConfirmKind::Stale => {
                            self.stats.stale_confirms += 1;
                            trace!(
                                block_no = c.block_no,
                                timestamp = c.timestamp,
                                "Received RDPSND wave confirm for a wave whose block number was already reused"
                            );
                        }
                        ConfirmKind::Unmatched => {
                            self.stats.unmatched_confirms += 1;
                            trace!(
                                block_no = c.block_no,
                                timestamp = c.timestamp,
                                "Received RDPSND wave confirm for a block with no wave awaiting one"
                            );
                        }
                    }
                    self.handler.wave_confirm(c.block_no, c.timestamp);
                } else {
                    debug!(?pdu, "Ignoring RDPSND PDU received after negotiation");
                }
                vec![]
            }
            state => {
                error!(?state, ?pdu, "Received an RDPSND PDU in a state that expects none");
                vec![]
            }
        };
        Ok(msg)
    }

    /// Processes one PDU received on `carrier`, ignoring it when the negotiation runs on the other channel.
    fn process_on(&mut self, carrier: Carrier, payload: &[u8]) -> PduResult<Vec<ServerOutput>> {
        if self.carrier != Some(carrier) {
            debug!(
                ?carrier,
                negotiated_on = ?self.carrier,
                "Ignoring RDPSND PDU on a channel the negotiation does not run on"
            );
            return Ok(vec![]);
        }
        self.process(payload)
    }
}

impl Drop for AudioOutputServer {
    fn drop(&mut self) {
        self.stop();
    }
}

type SharedServer = Arc<Mutex<AudioOutputServer>>;

fn lock(server: &SharedServer) -> MutexGuard<'_, AudioOutputServer> {
    server.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Audio output server on the `RDPSND` static virtual channel.
///
/// Created with [`new`](Self::new) to serve the static channel alone, or with [`new_dynamic`](Self::new_dynamic) together with an [`RdpsndDvcServer`] that it falls back from.
#[derive(Debug)]
pub struct RdpsndServer {
    inner: SharedServer,
}

impl RdpsndServer {
    pub const NAME: ChannelName = ChannelName::from_static(b"rdpsnd\0\0");

    pub fn new(handler: Box<dyn RdpsndServerHandler>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(AudioOutputServer::new(handler, None))),
        }
    }

    /// Serves audio output on `AUDIO_PLAYBACK_DVC`, and on the `RDPSND` static channel when the client declines the dynamic one, as Windows servers do ([MS-RDPEA] 3.1.3 "Initialization", product behavior note 11).
    ///
    /// Register the returned [`RdpsndDvcServer`] with the `DRDYNVC` channel and attach this processor as the static channel.
    /// Its [`start`](SvcProcessor::start) sends nothing while the dynamic channel is on offer; once the client declines it, [`start_deferred`](Self::start_deferred) opens the exchange on the static channel.
    /// Call [`decline_dynamic_channel`](Self::decline_dynamic_channel) for a client that did not join `DRDYNVC`.
    ///
    /// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
    pub fn new_dynamic(handler: Box<dyn RdpsndServerHandler>) -> (Self, RdpsndDvcServer) {
        let inner = Arc::new(Mutex::new(AudioOutputServer::new(handler, Some(DvcState::Offered))));
        let dvc = RdpsndDvcServer {
            inner: Arc::clone(&inner),
        };
        (Self { inner }, dvc)
    }

    fn lock(&self) -> MutexGuard<'_, AudioOutputServer> {
        lock(&self.inner)
    }

    pub fn version(&self) -> PduResult<pdu::Version> {
        self.lock().version()
    }

    /// Whether negotiation has finished on this channel and a format was accepted, so wave data
    /// has somewhere to go.
    pub fn is_ready(&self) -> bool {
        self.lock().is_ready_on(Carrier::Static)
    }

    #[cfg(feature = "__test")]
    pub fn stats(&self) -> StreamStats {
        self.lock().stats.clone()
    }

    pub fn flags(&self) -> PduResult<pdu::AudioFormatFlags> {
        self.lock().flags()
    }

    pub fn training_pdu(&mut self) -> PduResult<RdpsndSvcMessages> {
        Ok(svc_messages(AudioOutputServer::training_pdu()))
    }

    pub fn wave(&mut self, data: Vec<u8>, ts: u32) -> PduResult<RdpsndSvcMessages> {
        Ok(svc_messages(self.lock().wave(Carrier::Static, data, ts)?))
    }

    /// Sends a wave in `format` instead of the one [`RdpsndServerHandler::choose_format`] returned.
    ///
    /// Returns `None`, and sends nothing, when the connected client did not accept `format`.
    /// A [`NegotiatedFormat`] kept from an earlier connection can point elsewhere in this client's list.
    pub fn wave_in_format(
        &mut self,
        format: &NegotiatedFormat,
        data: Vec<u8>,
        ts: u32,
    ) -> PduResult<Option<RdpsndSvcMessages>> {
        Ok(self
            .lock()
            .wave_in_format(Carrier::Static, format, data, ts)?
            .map(svc_messages))
    }

    pub fn set_volume(&mut self, volume_left: u16, volume_right: u16) -> PduResult<RdpsndSvcMessages> {
        Ok(svc_messages(self.lock().set_volume(
            Carrier::Static,
            volume_left,
            volume_right,
        )?))
    }

    pub fn close(&mut self) -> PduResult<RdpsndSvcMessages> {
        Ok(svc_messages(self.lock().close(Carrier::Static)?))
    }

    /// Records that the client cannot open `AUDIO_PLAYBACK_DVC` because it did not join `DRDYNVC`, so [`start`](SvcProcessor::start) negotiates on the static channel.
    ///
    /// Does nothing for a processor created with [`new`](Self::new).
    pub fn decline_dynamic_channel(&mut self) {
        let mut inner = self.lock();
        if inner.dvc == Some(DvcState::Offered) {
            debug!("The client cannot open AUDIO_PLAYBACK_DVC; RDPSND carries the audio output");
            inner.dvc = Some(DvcState::Declined);
        }
    }

    /// Opens the exchange on the static channel once the client has declined `AUDIO_PLAYBACK_DVC`.
    ///
    /// Returns the PDUs to send on the static channel, or `None` when the static channel was not started yet, the dynamic channel is still on offer or carries the audio, or the exchange already started.
    pub fn start_deferred(&mut self) -> Option<RdpsndSvcMessages> {
        let mut inner = self.lock();
        if !(inner.static_deferred && inner.dvc == Some(DvcState::Declined) && inner.carrier.is_none()) {
            return None;
        }
        inner.static_deferred = false;
        Some(svc_messages(inner.begin(Carrier::Static)))
    }
}

impl_as_any!(RdpsndServer);

/// The largest message reassembled from a client.
///
/// Its formats, confirmations and training replies are a few kilobytes in practice.
/// The 16-bit `BodySize` of the MS-RDPEA [2.2.1] RDPSND PDU Header (SNDPROLOG) keeps each to 65,539 bytes, about a
/// quarter of the limit.
///
/// [2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/863d154b-dbe0-4781-979d-fa48daed721e
const MAX_MESSAGE_SIZE: usize = 256 * 1024;

impl SvcProcessor for RdpsndServer {
    fn channel_name(&self) -> ChannelName {
        Self::NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let outputs = self.lock().process_on(Carrier::Static, payload)?;
        Ok(outputs.into_iter().map(SvcMessage::from).collect())
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        let mut inner = self.lock();
        match inner.dvc {
            Some(DvcState::Offered) => {
                debug!("Deferring RDPSND until the client answers for AUDIO_PLAYBACK_DVC");
                inner.static_deferred = true;
                Ok(vec![])
            }
            Some(DvcState::Opened | DvcState::Closed) => {
                debug!("Not starting RDPSND: AUDIO_PLAYBACK_DVC carries the audio output");
                Ok(vec![])
            }
            None | Some(DvcState::Declined) => {
                Ok(inner.begin(Carrier::Static).into_iter().map(SvcMessage::from).collect())
            }
        }
    }
}

impl SvcServerProcessor for RdpsndServer {}

/// Audio output server on the `AUDIO_PLAYBACK_DVC` dynamic virtual channel ([MS-RDPEA] 2.1 "Transport").
///
/// Created by [`RdpsndServer::new_dynamic`], with which it shares one stream.
/// The exchange is the one the static channel carries: the server opens it with its format list once the client creates the channel.
///
/// [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea/bea2d5cf-e3b9-4419-92e5-0e074ff9bc5b
#[derive(Debug)]
pub struct RdpsndDvcServer {
    inner: SharedServer,
}

impl RdpsndDvcServer {
    pub const NAME: &'static str = DVC_CHANNEL_NAME;

    fn lock(&self) -> MutexGuard<'_, AudioOutputServer> {
        lock(&self.inner)
    }

    /// Whether negotiation has finished on this channel and a format was accepted, so wave data
    /// has somewhere to go.
    pub fn is_ready(&self) -> bool {
        self.lock().is_ready_on(Carrier::Dynamic)
    }

    #[cfg(feature = "__test")]
    pub fn stats(&self) -> StreamStats {
        self.lock().stats.clone()
    }

    pub fn wave(&mut self, data: Vec<u8>, ts: u32) -> PduResult<Vec<DvcMessage>> {
        Ok(dvc_messages(self.lock().wave(Carrier::Dynamic, data, ts)?))
    }

    /// Sends a wave in `format` instead of the one [`RdpsndServerHandler::choose_format`] returned.
    ///
    /// Returns `None`, and sends nothing, when the connected client did not accept `format`.
    /// A [`NegotiatedFormat`] kept from an earlier connection can point elsewhere in this client's list.
    pub fn wave_in_format(
        &mut self,
        format: &NegotiatedFormat,
        data: Vec<u8>,
        ts: u32,
    ) -> PduResult<Option<Vec<DvcMessage>>> {
        Ok(self
            .lock()
            .wave_in_format(Carrier::Dynamic, format, data, ts)?
            .map(dvc_messages))
    }

    pub fn set_volume(&mut self, volume_left: u16, volume_right: u16) -> PduResult<Vec<DvcMessage>> {
        Ok(dvc_messages(self.lock().set_volume(
            Carrier::Dynamic,
            volume_left,
            volume_right,
        )?))
    }

    /// Builds the Close PDU, which tells the client the stream ends.
    ///
    /// Named apart from [`DvcProcessor::close`], which reports the channel closing.
    pub fn close_pdu(&mut self) -> PduResult<Vec<DvcMessage>> {
        Ok(dvc_messages(self.lock().close(Carrier::Dynamic)?))
    }
}

impl_as_any!(RdpsndDvcServer);

impl DvcProcessor for RdpsndDvcServer {
    fn channel_name(&self) -> &str {
        Self::NAME
    }

    fn max_message_size(&self) -> Option<usize> {
        Some(MAX_MESSAGE_SIZE)
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        let mut inner = self.lock();
        inner.dvc = Some(DvcState::Opened);
        if inner.carrier == Some(Carrier::Static) {
            debug!(
                channel_id,
                "Not using AUDIO_PLAYBACK_DVC: RDPSND already carries the audio output"
            );
            return Ok(vec![]);
        }
        debug!(channel_id, "AUDIO_PLAYBACK_DVC opened");
        inner.state = RdpsndState::Start;
        Ok(dvc_messages(inner.begin(Carrier::Dynamic)))
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        Ok(dvc_messages(self.lock().process_on(Carrier::Dynamic, payload)?))
    }

    fn close(&mut self, channel_id: u32) {
        let mut inner = self.lock();
        inner.dvc = Some(DvcState::Closed);
        if inner.carrier == Some(Carrier::Dynamic) {
            debug!(channel_id, "AUDIO_PLAYBACK_DVC closed; audio output stopped");
            inner.carrier = None;
            inner.stop();
        }
    }
}

impl DvcServerProcessor for RdpsndDvcServer {
    fn creation_failed(&mut self, channel_id: u32, status: CreationStatus) {
        let mut inner = self.lock();
        inner.dvc = Some(DvcState::Declined);
        if inner.static_deferred {
            debug!(
                channel_id,
                ?status,
                "The client declined AUDIO_PLAYBACK_DVC; falling back to RDPSND"
            );
        } else {
            // The static channel is started before the dynamic channel is offered, so it was not started at all.
            warn!(
                channel_id,
                ?status,
                "The client declined AUDIO_PLAYBACK_DVC and RDPSND was not started; no audio output"
            );
        }
    }
}

/// Build the set of formats common to the server (`server_formats`, kept in the
/// server's preference order) and the client (`client_formats`), each tagged
/// with its `wFormatNo` — its index in the *client's* list, which is what the
/// client resolves waves against (MS-RDPEA). The result mirrors the server's
/// ordering so the handler can express preference simply by `get_formats`
/// order, while the `wFormatNo` always points into the client list.
#[cfg_attr(feature = "__test", visibility::make(pub))]
fn negotiate_formats(
    server_formats: &[pdu::AudioFormat],
    client_formats: &[pdu::AudioFormat],
) -> Vec<NegotiatedFormat> {
    server_formats
        .iter()
        .filter_map(|server_format| {
            client_formats
                .iter()
                .position(|client_fmt| client_fmt.matches_for_negotiation(server_format))
                .and_then(|idx| u16::try_from(idx).ok())
                .map(|wformat_no| NegotiatedFormat {
                    format: server_format.clone(),
                    wformat_no,
                })
        })
        .collect()
}
