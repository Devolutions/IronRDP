//! Pieces shared by the drivers of the bridge and of the side transport.

use std::collections::VecDeque;
use std::io;

use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant};

/// Bytes buffered between the stream and its reader or writer.
const STREAM_BUFFER: usize = 256 * 1024;

/// Largest amount of stream bytes read from the local side at once.
const LOCAL_READ: usize = 16 * 1024;

/// Bytes the driver holds in either direction before it stops taking more: written bytes waiting for room in the send
/// window, and received bytes waiting for the local reader; IronRDP's choice.
pub(crate) const MAX_HELD: usize = 256 * 1024;

/// Spawns the driver of a new stream and waits, for at most `open_timeout`, until it reports the stream open.
///
/// `driver` gets the driver's end of the stream and the sender of the report, which carries the MTU or why the stream
/// did not open; the future it returns runs as the driver task.
/// `name` names the transport in errors.
/// Returns the user's end of the stream, the MTU and the driver task.
pub(crate) async fn open_stream<F>(
    name: &str,
    open_timeout: Duration,
    driver: impl FnOnce(DuplexStream, oneshot::Sender<io::Result<u16>>) -> F,
) -> io::Result<(DuplexStream, u16, JoinHandle<()>)>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (stream, local) = tokio::io::duplex(STREAM_BUFFER);
    let (opened_tx, opened_rx) = oneshot::channel();
    // Aborted on every way out but success, including this future being dropped.
    let task = AbortOnDrop::new(tokio::spawn(driver(local, opened_tx)));

    match tokio::time::timeout(open_timeout, opened_rx).await {
        Ok(Ok(Ok(mtu))) => Ok((stream, mtu, task.into_inner())),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(_)) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            format!("{name} stopped while opening"),
        )),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{name} did not open in time"),
        )),
    }
}

/// What woke the driver up in [`LocalSide::wait`].
pub(crate) enum Wake<'a> {
    /// A packet of this length arrived on the link.
    Link(usize),
    /// The local writer wrote these bytes, for the transport to send.
    Written(&'a [u8]),
    /// The local side moved on its own: its writer shut down, or its reader took received bytes.
    Local,
    /// The deadline passed.
    Timer,
}

/// The driver's end of the stream: bytes the user writes come out of it, and bytes from the peer go into it.
pub(crate) struct LocalSide {
    reader: ReadHalf<DuplexStream>,
    writer: WriteHalf<DuplexStream>,
    chunk: Vec<u8>,
    /// Whether the user's writer shut down or went away, so that no more bytes come.
    input_ended: bool,
    received: PendingOutput,
}

impl LocalSide {
    pub(crate) fn new(local: DuplexStream) -> Self {
        let (reader, writer) = tokio::io::split(local);
        Self {
            reader,
            writer,
            chunk: vec![0; LOCAL_READ],
            input_ended: false,
            received: PendingOutput::default(),
        }
    }

    /// Whether the user's writer shut down or went away, so that no more bytes come.
    pub(crate) fn input_ended(&self) -> bool {
        self.input_ended
    }

    /// Queues bytes received from the peer for the user's reader.
    pub(crate) fn push(&mut self, data: Vec<u8>) {
        self.received.push(data);
    }

    /// Waits for a packet from `link`, bytes from the user's writer, room for the user's reader, or `deadline`.
    ///
    /// Each side waits while the other holds too much: a transport without `room` for more bytes pauses the user's
    /// writer, and a user's reader that falls behind pauses the link.
    /// `link` is polled only while the user's reader keeps up, and must be cancel-safe.
    pub(crate) async fn wait(
        &mut self,
        link: impl Future<Output = io::Result<usize>>,
        room: bool,
        deadline: Option<Instant>,
    ) -> io::Result<Wake<'_>> {
        enum Ready {
            Link(usize),
            Read(usize),
            Delivered(io::Result<usize>),
            Timer,
        }

        let read_local = !self.input_ended && room;
        let read_link = self.received.len() < MAX_HELD;
        let ready = tokio::select! {
            read = link, if read_link => Ready::Link(read?),
            read = self.reader.read(&mut self.chunk), if read_local => Ready::Read(read?),
            written = self.writer.write(self.received.front()), if !self.received.is_empty() => Ready::Delivered(written),
            () = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => core::future::pending().await,
                }
            } => Ready::Timer,
        };
        match ready {
            Ready::Link(length) => Ok(Wake::Link(length)),
            Ready::Read(0) => {
                self.input_ended = true;
                Ok(Wake::Local)
            }
            Ready::Read(length) => Ok(Wake::Written(&self.chunk[..length])),
            Ready::Delivered(written) => {
                self.received.delivered(written)?;
                Ok(Wake::Local)
            }
            Ready::Timer => Ok(Wake::Timer),
        }
    }

    /// Hands every received byte to the user's reader, waiting for it, then ends the stream.
    pub(crate) async fn close(&mut self) -> io::Result<()> {
        self.received.write_all_to(&mut self.writer).await?;
        self.writer.shutdown().await
    }
}

/// Stream bytes received from the peer and not yet taken by the local reader.
///
/// The driver hands them out with [`Self::front`] beside its other work, rather than waiting for the reader.
#[derive(Debug, Default)]
struct PendingOutput {
    chunks: VecDeque<Vec<u8>>,
    /// Bytes of the first chunk already handed out.
    offset: usize,
    len: usize,
    /// Whether the local reader is gone, so that received bytes are dropped.
    discard: bool,
}

impl PendingOutput {
    fn push(&mut self, data: Vec<u8>) {
        if !self.discard && !data.is_empty() {
            self.len += data.len();
            self.chunks.push_back(data);
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes to hand out next.
    fn front(&self) -> &[u8] {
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
    fn delivered(&mut self, written: io::Result<usize>) -> io::Result<()> {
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
    async fn write_all_to<W: AsyncWrite + Unpin>(&mut self, writer: &mut W) -> io::Result<()> {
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
struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn new(task: JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    fn into_inner(mut self) -> JoinHandle<()> {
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
