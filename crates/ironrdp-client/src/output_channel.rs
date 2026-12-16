//! Output-event channel with per-event drop policy.
//!
//! See <https://github.com/Devolutions/IronRDP/issues/1330> for the design rationale.
//!
//! `RdpOutputEvent` mixes rare, correctness-sensitive control events (a failed
//! connection, a completed RAIL launch) with high-frequency display state
//! (framebuffer images, pointer position) that a slow consumer can safely fall
//! behind on as long as it eventually sees the *latest* value. [`DropPolicy`]
//! classifies each variant; [`OutputEventSender`]/[`OutputEventReceiver`] realize
//! the classification without the consumer needing to know which underlying
//! channel a given event arrived on.

use core::num::NonZeroU16;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ironrdp_graphics::pointer::DecodedPointer;
use tokio::sync::{Notify, mpsc, watch};

use crate::rdp::RdpOutputEvent;

/// How an [`RdpOutputEvent`] should be queued when the consumer can't keep up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DropPolicy {
    /// Never drop. The sender backpressures until the consumer catches up (or
    /// the session closes).
    MustDeliver,
    /// Only the latest value matters. Sending never blocks; a new value always
    /// replaces whatever was pending.
    LatestOnly,
}

/// The three states a cursor's appearance can be in: showing the platform
/// default, hidden, or showing a specific bitmap. Mutually exclusive, so kept
/// on one [`LatestSlot`] (see [`LatestPayload::PointerAppearance`]) rather than
/// three independent ones: a later appearance always supersedes an earlier one
/// this way regardless of which specific variant either was. Three independent
/// slots would let an older appearance sent to one slot outlive a newer
/// appearance sent to a different slot, since delivery order across
/// independent slots doesn't track send order between them.
enum PointerAppearance {
    Default,
    Hidden,
    Bitmap(Arc<DecodedPointer>),
}

impl From<PointerAppearance> for RdpOutputEvent {
    fn from(appearance: PointerAppearance) -> Self {
        match appearance {
            PointerAppearance::Default => RdpOutputEvent::PointerDefault,
            PointerAppearance::Hidden => RdpOutputEvent::PointerHidden,
            PointerAppearance::Bitmap(pointer) => RdpOutputEvent::PointerBitmap(pointer),
        }
    }
}

/// The payload carried by each [`DropPolicy::LatestOnly`] variant, not the full
/// [`RdpOutputEvent`]: the enum as a whole isn't `Clone` (`AutoReconnecting`
/// carries a `oneshot::Sender`). [`LatestSlot`] takes ownership on delivery
/// rather than cloning out of a borrow, so this type doesn't need `Clone`
/// either. Reconstructed into the matching `RdpOutputEvent` variant on receive.
enum LatestPayload {
    Image {
        buffer: Vec<u32>,
        width: NonZeroU16,
        height: NonZeroU16,
    },
    PointerAppearance(PointerAppearance),
    PointerPosition {
        x: u16,
        y: u16,
    },
}

impl From<LatestPayload> for RdpOutputEvent {
    fn from(payload: LatestPayload) -> Self {
        match payload {
            LatestPayload::Image { buffer, width, height } => RdpOutputEvent::Image { buffer, width, height },
            LatestPayload::PointerAppearance(appearance) => appearance.into(),
            LatestPayload::PointerPosition { x, y } => RdpOutputEvent::PointerPosition { x, y },
        }
    }
}

/// A single-slot "latest value wins" cell. Sending always replaces whatever is
/// currently pending, dropping it; receiving takes ownership of the pending
/// value directly, leaving the slot empty. This is the property
/// [`tokio::sync::watch`] doesn't have: its receiver clones out of a borrowed
/// reference and its sender keeps its own copy after delivery. For a payload
/// as large as a decoded framebuffer, that's a full copy on every delivery and
/// double the steady-state memory for no reason, since the sender's copy is
/// never read again once superseded.
struct LatestSlot<T> {
    value: Mutex<Option<T>>,
    notify: Notify,
}

impl<T> LatestSlot<T> {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    /// Replaces whatever's pending. Never blocks.
    fn send(&self, value: T) {
        *self.value.lock().expect("not poisoned") = Some(value);
        self.notify.notify_one();
    }

    /// Takes the pending value without waiting, if there is one.
    fn try_take(&self) -> Option<T> {
        self.value.lock().expect("not poisoned").take()
    }

    /// Waits for a value to be pending, then takes it, leaving the slot empty.
    async fn recv(&self) -> T {
        loop {
            if let Some(value) = self.try_take() {
                return value;
            }
            self.notify.notified().await;
        }
    }
}

/// The [`DropPolicy::LatestOnly`] variants, each on its own [`LatestSlot`] so an
/// update to one never clobbers a pending update to another.
struct LatestSlots {
    image: LatestSlot<LatestPayload>,
    pointer_appearance: LatestSlot<LatestPayload>,
    pointer_position: LatestSlot<LatestPayload>,
}

/// Teams call video waiting for the front end.
///
/// Removals are never dropped, as a lost removal would leave the element's last picture on screen. A change waiting for
/// the front end takes the state of a later change of the same element, so each element has at most a removal and a
/// change waiting, however fast the session changes it. Each element keeps only its latest picture, which the receiver
/// takes as fairly as the desktop image, so a busy call never holds back desktop or pointer updates.
#[cfg(feature = "teams-webrtc")]
#[derive(Default)]
struct TeamsVideoQueue {
    state: Mutex<TeamsVideoState>,
    notify: Notify,
}

#[cfg(feature = "teams-webrtc")]
#[derive(Default)]
struct TeamsVideoState {
    /// Raised for each connection and when one ends, so that a renderer of an earlier connection queues nothing.
    connection: u64,
    /// INVARIANT: per element, at most a removal followed by a change.
    changes: VecDeque<crate::teams::TeamsVideoEvent>,
    /// INVARIANT: at most one picture per element, each for an element in `elements`.
    pictures: VecDeque<(u64, crate::teams::VideoFrame)>,
    /// The elements announced by a change and not removed since, with the stream each shows, as the front end knows
    /// them once it has every queued change.
    elements: std::collections::BTreeMap<u64, Option<u64>>,
}

#[cfg(feature = "teams-webrtc")]
impl TeamsVideoState {
    /// Forgets everything queued, as the front end forgets every element when a connection ends.
    fn retire(&mut self) {
        self.connection += 1;
        self.changes.clear();
        self.pictures.clear();
        self.elements.clear();
    }

    fn push(&mut self, event: crate::teams::TeamsVideoEvent) {
        use crate::teams::TeamsVideoEvent;

        match event {
            TeamsVideoEvent::Frame { element_id, frame } => {
                // The front end ignores a picture for an element it does not know.
                if !self.elements.contains_key(&element_id) {
                    return;
                }
                match self.pictures.iter_mut().find(|(queued, _)| *queued == element_id) {
                    // The element keeps its place among the pictures.
                    Some((_, queued)) => *queued = frame,
                    None => self.pictures.push_back((element_id, frame)),
                }
            }
            TeamsVideoEvent::ElementChanged { element_id, ref state } => {
                // A picture of the stream the element showed before must not follow the change.
                if self
                    .elements
                    .insert(element_id, state.stream)
                    .is_some_and(|stream| stream != state.stream)
                {
                    self.pictures.retain(|(queued, _)| *queued != element_id);
                }
                let last = self
                    .changes
                    .iter_mut()
                    .rev()
                    .find(|queued| queued.element_id() == element_id);
                match last {
                    // The front end applies the latest state alone, so the waiting change takes it in its place.
                    Some(queued @ TeamsVideoEvent::ElementChanged { .. }) => *queued = event,
                    _ => self.changes.push_back(event),
                }
            }
            TeamsVideoEvent::ElementRemoved { element_id } => {
                self.elements.remove(&element_id);
                self.pictures.retain(|(queued, _)| *queued != element_id);
                // A waiting change shows nothing the removal leaves on screen, and one waiting removal suffices.
                self.changes.retain(|queued| {
                    !matches!(queued, TeamsVideoEvent::ElementChanged { element_id: queued, .. } if *queued == element_id)
                });
                let removal_waits = self.changes.iter().any(|queued| queued.element_id() == element_id);
                if !removal_waits {
                    self.changes.push_back(event);
                }
            }
        }
    }

    fn pop(&mut self) -> Option<crate::teams::TeamsVideoEvent> {
        self.changes.pop_front().or_else(|| {
            self.pictures
                .pop_front()
                .map(|(element_id, frame)| crate::teams::TeamsVideoEvent::Frame { element_id, frame })
        })
    }
}

#[cfg(feature = "teams-webrtc")]
impl TeamsVideoQueue {
    fn state(&self) -> std::sync::MutexGuard<'_, TeamsVideoState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn try_pop(&self) -> Option<crate::teams::TeamsVideoEvent> {
        self.state().pop()
    }

    async fn recv(&self) -> crate::teams::TeamsVideoEvent {
        loop {
            if let Some(event) = self.try_pop() {
                return event;
            }
            self.notify.notified().await;
        }
    }
}

/// Where one connection's Teams video renderer queues its events for the front end.
///
/// A sink of an earlier connection queues nothing: the front end forgot that connection's elements, and its element
/// IDs may be reused.
#[cfg(feature = "teams-webrtc")]
pub(crate) struct TeamsVideoSink {
    queue: Arc<TeamsVideoQueue>,
    connection: u64,
}

#[cfg(feature = "teams-webrtc")]
impl TeamsVideoSink {
    pub(crate) fn push(&self, event: crate::teams::TeamsVideoEvent) {
        let mut state = self.queue.state();
        if state.connection != self.connection {
            return;
        }
        state.push(event);
        drop(state);
        self.queue.notify.notify_one();
    }
}

/// Sending half of the output-event channel. Dispatches each event by
/// [`RdpOutputEvent::drop_policy`].
#[derive(Clone)]
pub struct OutputEventSender {
    must_deliver: mpsc::Sender<RdpOutputEvent>,
    latest: Arc<LatestSlots>,
    #[cfg(feature = "teams-webrtc")]
    teams_video: Arc<TeamsVideoQueue>,
    /// Events raised from synchronous callbacks, waiting for the session loop to deliver them.
    deferred: Arc<Mutex<VecDeque<RdpOutputEvent>>>,
}

/// Receiving half of the output-event channel.
pub struct OutputEventReceiver {
    must_deliver: mpsc::Receiver<RdpOutputEvent>,
    latest: Arc<LatestSlots>,
    #[cfg(feature = "teams-webrtc")]
    teams_video: Arc<TeamsVideoQueue>,
}

/// Creates a bounded output-event channel. `capacity` bounds only the
/// [`DropPolicy::MustDeliver`] side; [`DropPolicy::LatestOnly`] events never
/// queue, so no capacity applies to them.
pub fn output_channel(capacity: usize) -> (OutputEventSender, OutputEventReceiver) {
    let (must_deliver_tx, must_deliver_rx) = mpsc::channel(capacity);
    let latest = Arc::new(LatestSlots {
        image: LatestSlot::new(),
        pointer_appearance: LatestSlot::new(),
        pointer_position: LatestSlot::new(),
    });
    #[cfg(feature = "teams-webrtc")]
    let teams_video = Arc::new(TeamsVideoQueue::default());

    let sender = OutputEventSender {
        must_deliver: must_deliver_tx,
        latest: Arc::clone(&latest),
        #[cfg(feature = "teams-webrtc")]
        teams_video: Arc::clone(&teams_video),
        deferred: Arc::default(),
    };
    let receiver = OutputEventReceiver {
        must_deliver: must_deliver_rx,
        latest,
        #[cfg(feature = "teams-webrtc")]
        teams_video,
    };
    (sender, receiver)
}

impl OutputEventSender {
    /// Starts queuing the Teams video of a new connection, dropping what an earlier one left queued.
    #[cfg(feature = "teams-webrtc")]
    pub(crate) fn teams_video_sink(&self) -> TeamsVideoSink {
        let mut state = self.teams_video.state();
        state.retire();
        TeamsVideoSink {
            queue: Arc::clone(&self.teams_video),
            connection: state.connection,
        }
    }

    /// Clears a pending pointer appearance when committing a connection-boundary control event.
    ///
    /// [`OutputEventReceiver::recv`] prioritizes [`DropPolicy::MustDeliver`] over
    /// [`DropPolicy::LatestOnly`], so an unconsumed pointer appearance from before the boundary
    /// would otherwise be delivered after the boundary event.
    fn invalidate_latest_for(&self, event: &RdpOutputEvent) {
        if matches!(
            event,
            RdpOutputEvent::Connected
                | RdpOutputEvent::DisplayResizeFallback(_)
                | RdpOutputEvent::ServerRedirected { .. }
                | RdpOutputEvent::Terminated(_)
                | RdpOutputEvent::ConnectionFailure(_)
        ) {
            let _ = self.latest.pointer_appearance.try_take();
        }
        // The front end forgets every Teams video element when the session ends, so nothing queued before may follow.
        #[cfg(feature = "teams-webrtc")]
        if matches!(
            event,
            RdpOutputEvent::ServerRedirected { .. }
                | RdpOutputEvent::Terminated(_)
                | RdpOutputEvent::ConnectionFailure(_)
        ) {
            self.teams_video.state().retire();
        }
    }

    /// Sends `event`, blocking only if its policy is [`DropPolicy::MustDeliver`]
    /// and the channel is full.
    pub async fn send(&self, event: RdpOutputEvent) -> Result<(), mpsc::error::SendError<RdpOutputEvent>> {
        match Self::split(event) {
            Ok(must_deliver) => {
                let permit = match self.must_deliver.reserve().await {
                    Ok(permit) => permit,
                    Err(_) => return Err(mpsc::error::SendError(must_deliver)),
                };
                self.invalidate_latest_for(&must_deliver);
                permit.send(must_deliver);
                Ok(())
            }
            Err(latest) => {
                self.send_latest(latest);
                Ok(())
            }
        }
    }

    /// Like [`Self::send`], but yields `Ok(false)` instead of blocking forever
    /// if `close_receiver` fires first. [`DropPolicy::LatestOnly`] events never
    /// block, so this only matters for [`DropPolicy::MustDeliver`].
    pub async fn send_cancellable(
        &self,
        event: RdpOutputEvent,
        close_receiver: &mut watch::Receiver<bool>,
    ) -> Result<bool, mpsc::error::SendError<RdpOutputEvent>> {
        match Self::split(event) {
            Ok(must_deliver) => {
                tokio::select! {
                    permit = self.must_deliver.reserve() => match permit {
                        Ok(permit) => {
                            self.invalidate_latest_for(&must_deliver);
                            permit.send(must_deliver);
                            Ok(true)
                        }
                        Err(_) => Err(mpsc::error::SendError(must_deliver)),
                    },
                    _ = close_receiver.changed() => Ok(false),
                }
            }
            Err(latest) => {
                self.send_latest(latest);
                Ok(true)
            }
        }
    }

    /// Queues `event` for [`Self::send_deferred`] without blocking or dropping it.
    ///
    /// For callbacks that run synchronously inside the session loop, such as dynamic channel handlers, which cannot
    /// `.await` and must not lose a [`DropPolicy::MustDeliver`] event to a full channel.
    /// Clones of this sender share one queue.
    #[cfg(any(
        feature = "w365",
        feature = "multipoint",
        feature = "remote-assistance",
        feature = "rdsredir",
        all(windows, feature = "wslg")
    ))]
    pub(crate) fn defer(&self, event: RdpOutputEvent) {
        self.deferred.lock().expect("not poisoned").push_back(event);
    }

    /// Sends every event queued by [`Self::defer`] in order, each as [`Self::send_cancellable`] would.
    ///
    /// Yields `Ok(false)` if `close_receiver` fires first; events not sent yet, including the one waiting for room,
    /// stay queued.
    pub(crate) async fn send_deferred(
        &self,
        close_receiver: &mut watch::Receiver<bool>,
    ) -> Result<bool, mpsc::error::SendError<RdpOutputEvent>> {
        loop {
            let Some(event) = self.deferred.lock().expect("not poisoned").pop_front() else {
                return Ok(true);
            };
            match Self::split(event) {
                Ok(must_deliver) => {
                    // Waiting for a permit rather than inside `send` keeps the event if the close wins.
                    tokio::select! {
                        permit = self.must_deliver.reserve() => match permit {
                            Ok(permit) => {
                                self.invalidate_latest_for(&must_deliver);
                                permit.send(must_deliver);
                            }
                            Err(_) => return Err(mpsc::error::SendError(must_deliver)),
                        },
                        _ = close_receiver.changed() => {
                            self.deferred.lock().expect("not poisoned").push_front(must_deliver);
                            return Ok(false);
                        }
                    }
                }
                Err(latest) => self.send_latest(latest),
            }
        }
    }

    #[cfg(feature = "__test")]
    #[doc(hidden)]
    pub async fn __test_send_deferred(
        &self,
        close_receiver: &mut watch::Receiver<bool>,
    ) -> Result<bool, mpsc::error::SendError<RdpOutputEvent>> {
        self.send_deferred(close_receiver).await
    }

    /// Best-effort send used for out-of-band producers (e.g. a Hyper-V
    /// framebuffer callback) that cannot `.await`. [`DropPolicy::MustDeliver`]
    /// events use `try_send` and are dropped, matching a plain channel's
    /// existing full-queue behavior; [`DropPolicy::LatestOnly`] events always
    /// succeed.
    pub fn try_send(&self, event: RdpOutputEvent) -> Result<(), mpsc::error::TrySendError<RdpOutputEvent>> {
        match Self::split(event) {
            Ok(must_deliver) => match self.must_deliver.try_reserve() {
                Ok(permit) => {
                    self.invalidate_latest_for(&must_deliver);
                    permit.send(must_deliver);
                    Ok(())
                }
                Err(mpsc::error::TrySendError::Full(())) => Err(mpsc::error::TrySendError::Full(must_deliver)),
                Err(mpsc::error::TrySendError::Closed(())) => Err(mpsc::error::TrySendError::Closed(must_deliver)),
            },
            Err(latest) => {
                self.send_latest(latest);
                Ok(())
            }
        }
    }

    /// Classifies `event` per [`RdpOutputEvent::drop_policy`], returning it
    /// unchanged for [`DropPolicy::MustDeliver`] (`Ok`) or as its
    /// [`LatestPayload`] for [`DropPolicy::LatestOnly`] (`Err`, chosen only so
    /// callers can use `?`-free `match`/`Result` combinators; not a failure).
    fn split(event: RdpOutputEvent) -> Result<RdpOutputEvent, LatestPayload> {
        if event.drop_policy() != DropPolicy::LatestOnly {
            return Ok(event);
        }
        Err(match event {
            RdpOutputEvent::Image { buffer, width, height } => LatestPayload::Image { buffer, width, height },
            RdpOutputEvent::PointerDefault => LatestPayload::PointerAppearance(PointerAppearance::Default),
            RdpOutputEvent::PointerHidden => LatestPayload::PointerAppearance(PointerAppearance::Hidden),
            RdpOutputEvent::PointerPosition { x, y } => LatestPayload::PointerPosition { x, y },
            RdpOutputEvent::PointerBitmap(pointer) => {
                LatestPayload::PointerAppearance(PointerAppearance::Bitmap(pointer))
            }
            other => unreachable!("drop_policy() said LatestOnly for a variant split() doesn't handle: {other:?}"),
        })
    }

    fn send_latest(&self, payload: LatestPayload) {
        let slot = match &payload {
            LatestPayload::Image { .. } => &self.latest.image,
            LatestPayload::PointerAppearance(_) => &self.latest.pointer_appearance,
            LatestPayload::PointerPosition { .. } => &self.latest.pointer_position,
        };
        slot.send(payload);
    }
}

impl OutputEventReceiver {
    /// Waits for the next event, whichever policy produced it.
    ///
    /// Checks [`DropPolicy::MustDeliver`] first, unconditionally, before
    /// waiting on anything else. A [`DropPolicy::LatestOnly`] slot fed by
    /// continuous traffic (a busy frame stream) can be ready on every single
    /// poll; selecting among branches without this check first would let that
    /// traffic starve correctness-sensitive events (`Connected`, a failure,
    /// termination) indefinitely, since a `LatestOnly` branch could win every
    /// single poll for as long as the traffic keeps up. Checking
    /// `must_deliver` unconditionally at the start of every call bounds the
    /// wait to at most the one `LatestOnly` delivery already in flight when a
    /// `MustDeliver` event arrives, never indefinite.
    pub async fn recv(&mut self) -> Option<RdpOutputEvent> {
        match self.must_deliver.try_recv() {
            Ok(event) => return Some(event),
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => return self.drain_latest_or_close(),
        }

        #[cfg(feature = "teams-webrtc")]
        let teams_video = &self.teams_video;
        #[cfg(not(feature = "teams-webrtc"))]
        let teams_video = &();
        tokio::select! {
            payload = self.latest.image.recv() => Some(payload.into()),
            event = next_teams_video(teams_video) => Some(event),
            payload = self.latest.pointer_appearance.recv() => Some(payload.into()),
            payload = self.latest.pointer_position.recv() => Some(payload.into()),
            event = self.must_deliver.recv() => match event {
                Some(event) => Some(event),
                None => self.drain_latest_or_close(),
            },
        }
    }

    /// The `must_deliver` side is closed and empty: no more `MustDeliver`
    /// events will ever arrive. Still deliver one pending `LatestOnly` value if
    /// there is one (e.g. the last frame) before reporting the channel closed,
    /// rather than dropping it silently. Called again on each subsequent
    /// `recv()` while `must_deliver` stays closed, so this drains every
    /// slot that had a pending value, one per call, the same way a bounded
    /// channel drains multiple queued items over multiple `recv()` calls.
    fn drain_latest_or_close(&self) -> Option<RdpOutputEvent> {
        #[cfg(feature = "teams-webrtc")]
        if let Some(event) = self.teams_video.try_pop() {
            return Some(RdpOutputEvent::TeamsVideo(event));
        }
        for slot in [
            &self.latest.image,
            &self.latest.pointer_appearance,
            &self.latest.pointer_position,
        ] {
            if let Some(payload) = slot.try_take() {
                return Some(payload.into());
            }
        }
        None
    }
}

/// The next Teams video event.
#[cfg(feature = "teams-webrtc")]
async fn next_teams_video(queue: &TeamsVideoQueue) -> RdpOutputEvent {
    RdpOutputEvent::TeamsVideo(queue.recv().await)
}

/// Never ready: there is no Teams video without the `teams-webrtc` feature.
#[cfg(not(feature = "teams-webrtc"))]
async fn next_teams_video(_: &()) -> RdpOutputEvent {
    core::future::pending().await
}
