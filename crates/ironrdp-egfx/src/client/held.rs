//! Commands held back behind H.264 pictures that an asynchronous decoder has not returned yet.

use core::time::Duration;
use std::collections::{BTreeSet, VecDeque};

use ironrdp_core::{Encode as _, MonotonicInstant};
use ironrdp_pdu::geometry::ExclusiveRectangle;

use crate::decode::{DecodedPicture, DecoderError, DecoderResult};
use crate::pdu::{Codec1Type, GfxPdu};

/// Upper bound on the commands held back behind H.264 pictures still decoding.
const MAX_HELD_COMMANDS: usize = 16384;

/// Upper bound on the encoded size of the commands held back, with the region rectangles of the
/// held pictures.
const MAX_HELD_COMMAND_BYTES: usize = 32 << 20;

/// Upper bound on the pictures submitted to a decoder and not returned yet, across all surfaces.
/// The server's frame acknowledgement window keeps a compliant server a few frames ahead.
const MAX_PENDING_PICTURES: usize = 16;

/// Upper bound on the bytes of the decoded pictures waiting behind an earlier one.
/// Sixteen 1080p RGBA pictures, or about forty in YUV 4:2:0.
const MAX_HELD_PICTURE_BYTES: usize = 128 << 20;

/// How long the graphics pipeline waits for an asynchronous H.264 decoder ([`H264Decoder::submit`]).
///
/// The wait of a picture starts when a [`GraphicsPipelineClient::poll_decoded`] finds it pending at
/// the head of the queue, not when it was submitted.
/// Pictures behind other stalled ones can therefore wait several deadlines before they are given up:
/// these bound each picture's wait at the head, not the time from submission to acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeTimeouts {
    /// After this wait, the decoder is asked to output what it holds back ([`H264Decoder::flush`]).
    pub flush_after: Duration,
    /// After this wait, the picture is given up: its update is dropped, its frame acknowledged, and its decoder reset.
    pub give_up_after: Duration,
}

impl DecodeTimeouts {
    /// Flushes after `flush_after` and gives up after `give_up_after`.
    pub fn new(flush_after: Duration, give_up_after: Duration) -> Self {
        Self {
            flush_after,
            give_up_after,
        }
    }
}

impl Default for DecodeTimeouts {
    /// Flushes after 100 ms, about three frames at 30 frames per second, and gives up after 2 s.
    fn default() -> Self {
        Self::new(Duration::from_millis(100), Duration::from_secs(2))
    }
}

/// The decoder a picture was submitted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DecoderKey {
    /// The decoder passed to [`GraphicsPipelineClient::new`].
    Shared,
    /// The decoder the factory made for this surface.
    Surface(u16),
}

/// A command held back behind an H.264 picture that is still decoding.
pub(super) enum Held {
    /// An H.264 update whose pictures were already submitted to its decoder.
    Picture(HeldPicture),
    /// A command to apply once everything before it applied.
    Pdu(GfxPdu),
}

pub(super) struct HeldPicture {
    pub(super) surface_id: u16,
    pub(super) decoder: DecoderKey,
    pub(super) update: HeldUpdate,
    /// What the decoder returned for each picture the update submitted, in submission order:
    /// `None` until it returns that one.
    /// INVARIANT: one entry for each picture `update` paints from, so at least one.
    pub(super) frames: Vec<Option<DecoderResult<DecodedPicture>>>,
    pub(super) waiting_since: Option<MonotonicInstant>,
    pub(super) flushed: bool,
}

/// What a held H.264 update paints once its pictures are out.
pub(super) enum HeldUpdate {
    /// One AVC420 picture, painted within its region rectangles.
    Avc420 {
        destination_rectangle: ExclusiveRectangle,
        region_rectangles: Vec<ExclusiveRectangle>,
    },
    /// The views of an AVC444 or AVC444v2 update, combined once both are out.
    Avc444(Avc444Views),
}

/// The views an AVC444 or AVC444v2 update carries, each with the rectangles it updates.
///
/// Its pictures are the main view's, then the auxiliary view's, for those it carries.
pub(super) struct Avc444Views {
    pub(super) codec_id: Codec1Type,
    pub(super) main: Option<Vec<ExclusiveRectangle>>,
    pub(super) auxiliary: Option<Vec<ExclusiveRectangle>>,
}

impl Avc444Views {
    fn rectangle_count(&self) -> usize {
        self.main.iter().chain(&self.auxiliary).map(Vec::len).sum()
    }
}

impl HeldPicture {
    fn rectangle_bytes(&self) -> usize {
        let count = match &self.update {
            HeldUpdate::Avc420 { region_rectangles, .. } => region_rectangles.len(),
            HeldUpdate::Avc444(views) => views.rectangle_count(),
        };
        count * size_of::<ExclusiveRectangle>()
    }

    /// Whether the decoder returned every picture of the update.
    pub(super) fn is_returned(&self) -> bool {
        self.frames.iter().all(Option::is_some)
    }
}

/// The held commands, with the resources they retain.
#[derive(Default)]
pub(super) struct HeldQueue {
    /// INVARIANT: empty, or starts with the oldest picture not painted yet.
    pub(super) commands: VecDeque<Held>,
    /// Held commands that end an H.264 stream, so H.264 pictures arriving after one are held
    /// undecoded until it applies: their decoder resets first, and must not have pictures pending then.
    stream_ends: usize,
    /// H.264 updates held undecoded, as they arrived behind a stream end. A later update is held
    /// behind them too, even once the stream end applied, so no decoder takes a picture ahead of an
    /// earlier one of its stream, such as the IDR picture a new surface starts with.
    undecoded_updates: usize,
    /// INVARIANT: the encoded size of the held `Held::Pdu` commands, plus the size of the region
    /// rectangles of the held pictures.
    command_bytes: usize,
    pictures: PictureCharges,
}

#[derive(Default)]
struct PictureCharges {
    /// INVARIANT: the bytes of the held pictures already returned.
    returned_bytes: usize,
    /// INVARIANT: the held pictures not returned yet.
    pending: usize,
}

impl PictureCharges {
    fn hold(&mut self, picture: &HeldPicture) {
        picture.frames.iter().for_each(|frame| self.hold_frame(frame));
    }

    fn release(&mut self, picture: &HeldPicture) {
        picture.frames.iter().for_each(|frame| self.release_frame(frame));
    }

    fn hold_frame(&mut self, frame: &Option<DecoderResult<DecodedPicture>>) {
        match frame {
            None => self.pending += 1,
            Some(Ok(frame)) => self.returned_bytes += frame.allocated_bytes(),
            Some(Err(_)) => {}
        }
    }

    fn release_frame(&mut self, frame: &Option<DecoderResult<DecodedPicture>>) {
        match frame {
            None => self.pending -= 1,
            Some(Ok(frame)) => self.returned_bytes -= frame.allocated_bytes(),
            Some(Err(_)) => {}
        }
    }

    fn resolve(&mut self, slot: &mut Option<DecoderResult<DecodedPicture>>, frame: DecoderResult<DecodedPicture>) {
        self.release_frame(slot);
        *slot = Some(frame);
        self.hold_frame(slot);
    }
}

impl HeldQueue {
    pub(super) fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub(super) fn has_pending(&self) -> bool {
        0 < self.pictures.pending
    }

    pub(super) fn can_release_all(&self) -> bool {
        !self.is_empty() && !self.has_pending()
    }

    /// Whether an H.264 update arriving now is held undecoded: a held command ends its stream, or
    /// an earlier update is held undecoded.
    pub(super) fn holds_back_h264(&self) -> bool {
        0 < self.stream_ends || 0 < self.undecoded_updates
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn push_picture(&mut self, picture: HeldPicture) {
        self.pictures.hold(&picture);
        self.command_bytes += picture.rectangle_bytes();
        self.commands.push_back(Held::Picture(picture));
    }

    pub(super) fn push_picture_front(&mut self, picture: HeldPicture) {
        self.pictures.hold(&picture);
        self.command_bytes += picture.rectangle_bytes();
        self.commands.push_front(Held::Picture(picture));
    }

    pub(super) fn push_command(&mut self, pdu: GfxPdu) {
        if ends_stream(&pdu) {
            self.stream_ends += 1;
        }
        if is_h264_update(&pdu) {
            self.undecoded_updates += 1;
        }
        self.command_bytes += pdu.size();
        self.commands.push_back(Held::Pdu(pdu));
    }

    pub(super) fn pop_front(&mut self) -> Option<Held> {
        let command = self.commands.pop_front()?;
        match &command {
            Held::Picture(picture) => {
                self.pictures.release(picture);
                self.command_bytes -= picture.rectangle_bytes();
            }
            Held::Pdu(pdu) => {
                if ends_stream(pdu) {
                    self.stream_ends -= 1;
                }
                if is_h264_update(pdu) {
                    self.undecoded_updates -= 1;
                }
                self.command_bytes -= pdu.size();
            }
        }
        Some(command)
    }

    /// Takes what each decoder returned so far for its pending pictures, oldest first, so returned
    /// pictures count against the budget even while an earlier picture of another decoder is pending.
    pub(super) fn collect(&mut self, mut poll: impl FnMut(DecoderKey) -> Option<DecoderResult<DecodedPicture>>) {
        let mut exhausted = BTreeSet::new();
        for command in &mut self.commands {
            let Held::Picture(picture) = command else {
                continue;
            };
            if exhausted.contains(&picture.decoder) {
                continue;
            }
            for slot in picture.frames.iter_mut().filter(|frame| frame.is_none()) {
                match poll(picture.decoder) {
                    Some(frame) => self.pictures.resolve(slot, frame),
                    None => {
                        exhausted.insert(picture.decoder);
                        break;
                    }
                }
            }
        }
    }

    /// Sets the result of the oldest pending picture of the oldest held update, when it is pending.
    pub(super) fn resolve_front(&mut self, frame: DecoderResult<DecodedPicture>) {
        if let Some(Held::Picture(picture)) = self.commands.front_mut()
            && let Some(slot) = picture.frames.iter_mut().find(|frame| frame.is_none())
        {
            self.pictures.resolve(slot, frame);
        }
    }

    pub(super) fn front_pending_decoder(&self) -> Option<DecoderKey> {
        match self.commands.front() {
            Some(Held::Picture(picture)) if !picture.is_returned() => Some(picture.decoder),
            _ => None,
        }
    }

    pub(super) fn front_wait_at_head(&mut self, now: MonotonicInstant) -> Duration {
        let Some(Held::Picture(picture)) = self.commands.front_mut() else {
            return Duration::ZERO;
        };
        now.duration_since(*picture.waiting_since.get_or_insert(now))
    }

    pub(super) fn mark_front_flushed(&mut self) -> bool {
        match self.commands.front_mut() {
            Some(Held::Picture(picture)) => !core::mem::replace(&mut picture.flushed, true),
            _ => false,
        }
    }

    pub(super) fn pending_decoders(&self) -> BTreeSet<DecoderKey> {
        self.commands
            .iter()
            .filter_map(|command| match command {
                Held::Picture(picture) if !picture.is_returned() => Some(picture.decoder),
                _ => None,
            })
            .collect()
    }

    /// Sets the result of the pending held pictures submitted to a decoder in `decoders`.
    pub(super) fn resolve_pending(&mut self, decoders: &BTreeSet<DecoderKey>, reason: &str) {
        for command in &mut self.commands {
            let Held::Picture(picture) = command else {
                continue;
            };
            if !decoders.contains(&picture.decoder) {
                continue;
            }
            for slot in picture.frames.iter_mut().filter(|frame| frame.is_none()) {
                self.pictures.resolve(slot, Err(DecoderError::msg(reason.to_owned())));
            }
        }
    }

    /// Whether the held commands retain more than their budget.
    pub(super) fn over_budget(&self) -> bool {
        MAX_HELD_COMMANDS < self.commands.len()
            || MAX_HELD_COMMAND_BYTES < self.command_bytes
            || MAX_HELD_PICTURE_BYTES < self.pictures.returned_bytes
            || MAX_PENDING_PICTURES < self.pictures.pending
    }
}

fn is_h264_update(pdu: &GfxPdu) -> bool {
    matches!(
        pdu,
        GfxPdu::WireToSurface1(wire)
            if matches!(wire.codec_id, Codec1Type::Avc420 | Codec1Type::Avc444 | Codec1Type::Avc444v2)
    )
}

fn ends_stream(pdu: &GfxPdu) -> bool {
    matches!(
        pdu,
        GfxPdu::ResetGraphics(_) | GfxPdu::CreateSurface(_) | GfxPdu::DeleteSurface(_) | GfxPdu::CapabilitiesConfirm(_)
    )
}
