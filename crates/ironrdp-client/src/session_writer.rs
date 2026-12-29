//! The sending side of an active session.
use std::collections::VecDeque;
use std::io;

use ironrdp_core::decode;
use ironrdp_pdu::mcs::SendDataRequest;
use ironrdp_pdu::x224::X224;
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};

/// A virtual channel frame above this size is sent in turns.
const BULK_THRESHOLD: usize = 32 * 1024;
/// Most bytes a turn hands to the transport, unless a single PDU is larger.
const TURN_LIMIT: usize = 16 * 1024;
/// Unsent bulk data beyond which sending more of it waits, as every other frame does.
const BULK_LIMIT: usize = 64 * 1024 * 1024;

/// Sends frames, letting the others overtake bulk virtual channel data such as a pasted picture.
///
/// Chunks of one channel can be interleaved with the PDUs of any other, but not with another message of the same
/// channel, as [3.1.5.2.2.1] Reassembly of Virtual Channel Data describes.
/// Frames of a channel with unsent bulk data therefore queue behind it, and channels with bulk data take turns.
///
/// [3.1.5.2.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a542bf19-1c86-4c80-ab3e-61449653abf6
pub(crate) struct SessionWriter<S> {
    framed: TokioFramed<S>,
    reorder: bool,
    /// INVARIANT: only the front channel can be in the middle of a turn.
    bulk: VecDeque<BulkChannel>,
    unsent: usize,
    needs_flush: bool,
}

struct BulkChannel {
    id: u16,
    /// INVARIANT: neither the queue nor any of its frames is empty.
    frames: VecDeque<Vec<u8>>,
    /// Bytes of the first frame the transport accepted.
    written: usize,
    /// End of the current turn in the first frame, always on a PDU boundary.
    ///
    /// INVARIANT: `written <= turn_end`
    turn_end: usize,
}

impl<S> SessionWriter<S>
where
    S: AsyncWrite + Send + Sync + Unpin,
{
    /// `reorder` must be false when frames are encrypted with a stream cipher before they get here, because the
    /// server decrypts them in the order they were encrypted.
    pub(crate) fn new(framed: TokioFramed<S>, reorder: bool) -> Self {
        Self {
            framed,
            reorder,
            bulk: VecDeque::new(),
            unsent: 0,
            needs_flush: false,
        }
    }

    /// Sends one or more complete PDUs, or queues them for [`Self::send_bulk`].
    ///
    /// Dropping the future can leave a PDU half sent, so the connection cannot be used any further.
    pub(crate) async fn send(&mut self, frame: Vec<u8>) -> io::Result<()> {
        let channel = self
            .reorder
            .then(|| decode::<X224<SendDataRequest<'_>>>(&frame).ok())
            .flatten()
            .map(|request| request.0.channel_id)
            .filter(|id| BULK_THRESHOLD < frame.len() || self.bulk.iter().any(|channel| channel.id == *id));
        let Some(id) = channel else {
            // Another PDU may only follow a whole one.
            while self
                .bulk
                .front()
                .is_some_and(|channel| channel.written < channel.turn_end)
            {
                self.write_turn().await?;
            }
            return self.framed.write_all(&frame).await;
        };

        while BULK_LIMIT <= self.unsent {
            self.send_bulk().await?;
        }
        self.unsent += frame.len();
        match self.bulk.iter_mut().find(|channel| channel.id == id) {
            Some(channel) => channel.frames.push_back(frame),
            None => self.bulk.push_back(BulkChannel {
                id,
                frames: VecDeque::from([frame]),
                written: 0,
                turn_end: 0,
            }),
        }
        Ok(())
    }

    /// Whether something is queued for the channel `id`.
    pub(crate) fn is_queued(&self, id: u16) -> bool {
        self.bulk.iter().any(|channel| channel.id == id)
    }

    /// Sends everything queued for the channel `id`. Other channels keep taking turns meanwhile.
    ///
    /// This method is cancellation safe, as [`Self::send_bulk`] is.
    pub(crate) async fn finish_channel(&mut self, id: u16) -> io::Result<()> {
        while self.is_queued(id) {
            self.send_bulk().await?;
        }
        self.framed.get_inner_mut().0.flush().await
    }

    /// Whether [`Self::send_bulk`] has something to do.
    pub(crate) fn has_bulk(&self) -> bool {
        self.needs_flush || !self.bulk.is_empty()
    }

    /// Sends a little of the queued bulk data once the transport took what it was given before.
    ///
    /// This method is cancellation safe: a turn it leaves unfinished is completed before anything else is sent.
    pub(crate) async fn send_bulk(&mut self) -> io::Result<()> {
        self.framed.get_inner_mut().0.flush().await?;
        self.needs_flush = false;

        let Some(channel) = self.bulk.front_mut() else {
            return Ok(());
        };
        if channel.written == channel.turn_end {
            let unsent = &channel.frames[0][channel.written..];
            let mut turn = 0;
            while let Ok(Some(pdu)) = ironrdp_pdu::find_size(&unsent[turn..])
                && (turn == 0 || turn + pdu.length <= TURN_LIMIT)
            {
                turn += pdu.length;
            }
            // `send` only queues encoded PDUs, so the fallback for anything else keeps it in one piece.
            channel.turn_end += if turn == 0 {
                unsent.len()
            } else {
                turn.min(unsent.len())
            };
        }
        self.write_turn().await
    }

    /// Writes some of the current turn, and gives the next channel its turn at the end of it.
    ///
    /// This method is cancellation safe, as [`AsyncWriteExt::write`] either writes or reports nothing.
    /// It offers the same bytes again after a cancellation, which TLS backends that already encrypted them rely on.
    // UNTESTED: that the bytes are the same, without which such a backend fails or corrupts the stream.
    // When changing this, interrupt a large clipboard message with input over TLS.
    async fn write_turn(&mut self) -> io::Result<()> {
        let Some(channel) = self.bulk.front_mut() else {
            return Ok(());
        };
        let turn = &channel.frames[0][channel.written..channel.turn_end];
        let written = self.framed.get_inner_mut().0.write(turn).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.needs_flush = true;
        self.unsent -= written;
        channel.written += written;

        if channel.written == channel.turn_end {
            if channel.written == channel.frames[0].len() {
                channel.frames.pop_front();
                channel.written = 0;
                channel.turn_end = 0;
            }
            if channel.frames.is_empty() {
                self.bulk.pop_front();
            } else {
                self.bulk.rotate_left(1);
            }
        }
        Ok(())
    }
}
