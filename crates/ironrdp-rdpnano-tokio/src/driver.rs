//! Pieces shared by the drivers of the bridge and of the side transport.

use std::collections::VecDeque;
use std::io;

use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Bytes buffered between the stream and its reader or writer.
pub(crate) const STREAM_BUFFER: usize = 256 * 1024;

/// Largest amount of stream bytes read from the local side at once.
pub(crate) const LOCAL_READ: usize = 16 * 1024;

/// Bytes the driver holds in either direction before it stops taking more: written bytes waiting for room in the send
/// window, and received bytes waiting for the local reader; IronRDP's choice.
pub(crate) const MAX_HELD: usize = 256 * 1024;

/// Sleeps until `at`, or forever without a deadline.
pub(crate) async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => core::future::pending().await,
    }
}

/// Stream bytes received from the peer and not yet taken by the local reader.
///
/// The driver hands them out with [`Self::front`] beside its other work, rather than waiting for the reader.
#[derive(Debug, Default)]
pub(crate) struct PendingOutput {
    chunks: VecDeque<Vec<u8>>,
    /// Bytes of the first chunk already handed out.
    offset: usize,
    len: usize,
    /// Whether the local reader is gone, so that received bytes are dropped.
    discard: bool,
}

impl PendingOutput {
    pub(crate) fn push(&mut self, data: Vec<u8>) {
        if !self.discard && !data.is_empty() {
            self.len += data.len();
            self.chunks.push_back(data);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes to hand out next.
    pub(crate) fn front(&self) -> &[u8] {
        self.chunks.front().map_or(&[], |chunk| &chunk[self.offset..])
    }

    /// Drops the first `count` bytes of [`Self::front`].
    fn consume(&mut self, count: usize) {
        self.offset += count;
        self.len -= count;
        if self.chunks.front().is_some_and(|chunk| chunk.len() <= self.offset) {
            self.chunks.pop_front();
            self.offset = 0;
        }
    }

    /// Records the result of writing [`Self::front`] to the local reader.
    ///
    /// A reader that is gone is not an error: the transport still sends what was written, then closes.
    pub(crate) fn delivered(&mut self, written: io::Result<usize>) -> io::Result<()> {
        match written {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => {
                self.consume(count);
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                self.chunks.clear();
                self.offset = 0;
                self.len = 0;
                self.discard = true;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Hands out every byte, waiting for the reader.
    pub(crate) async fn write_all_to<W: AsyncWrite + Unpin>(&mut self, writer: &mut W) -> io::Result<()> {
        while !self.is_empty() {
            let written = writer.write(self.front()).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.consume(written);
        }
        Ok(())
    }
}

/// Owns a driver task until it is handed to the stream it serves, aborting it when dropped before.
///
/// An `open` future cancelled while it waits for the handshake would otherwise leave the driver running.
#[derive(Debug)]
pub(crate) struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    pub(crate) fn new(task: JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    pub(crate) fn into_inner(mut self) -> JoinHandle<()> {
        self.0.take().expect("the task is only taken here")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}
