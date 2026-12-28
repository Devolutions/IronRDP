//! Only owned pixels and recording settings cross the apartment boundary.

use std::fs::{self, File};
use std::io::{self, Seek as _, Write as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::sync::atomic::AtomicI32;
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{ERROR_IO_PENDING, ERROR_TIMEOUT, HANDLE, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};

use super::*;

#[derive(Clone)]
pub(super) struct Settings {
    pub(super) video: bool,
    pub(super) dump: bool,
    pub(super) cursor: bool,
    pub(super) quality: u32,
    pub(super) fps: u32,
    pub(super) path: String,
    pub(super) pipe: String,
    id: Option<GUID>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            video: false,
            dump: false,
            cursor: false,
            quality: 5,
            fps: 0,
            path: String::new(),
            pipe: String::new(),
            id: None,
        }
    }
}

impl Settings {
    pub(super) fn session_id(&self, fallback: GUID) -> String {
        format!("{:?}", self.id.unwrap_or(fallback))
    }

    fn directory(&self, id: &str) -> io::Result<PathBuf> {
        let root = if self.path.is_empty() {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(io::ErrorKind::NotFound)?)
                .join("MsRdpEx")
                .join("recordings")
        } else {
            PathBuf::from(&self.path)
        };
        let path = root.join(id);
        fs::create_dir_all(&path)?;
        Ok(path)
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    pub(super) settings: Settings,
    worker: Option<Worker>,
    session: Session,
    failure: Arc<AtomicI32>,
}

struct Worker {
    frames: std_mpsc::SyncSender<Sample>,
    thread: JoinHandle<Session>,
}

struct Sample {
    size: (u16, u16),
    update_pos: (u16, u16),
    update_size: (u16, u16),
    pixels: Vec<u8>,
    time: Instant,
}

impl Recorder {
    pub(super) fn configure(&mut self, name: &str, value: &VARIANT) -> Result<()> {
        if self.worker.is_some() {
            return Err(Error::from_hresult(E_UNEXPECTED));
        }
        match name {
            "videorecordingquality" | "videorecordingframerate" => {
                let header = variant_header(value);
                if !matches!(header.vt, VT_UI4 | VT_I4) {
                    return Err(Error::from_hresult(DISP_E_TYPEMISMATCH));
                }
                if name == "videorecordingquality" {
                    self.settings.quality = unsafe { header.Anonymous.ulVal }.clamp(1, 10);
                } else {
                    self.settings.fps = match header.vt {
                        VT_I4 => unsafe { header.Anonymous.lVal }.clamp(0, 30) as u32,
                        _ => unsafe { header.Anonymous.ulVal }.min(30),
                    };
                }
            }
            _ => {
                let text = validate_activex_extended_string(variant_string(value, ptr::null_mut())?)?;
                if text.contains(['\0', '\r', '\n']) {
                    return Err(Error::from_hresult(E_INVALIDARG));
                }
                match name {
                    "recordingpath" => {
                        if !text.is_empty() && !Path::new(&text).is_absolute() {
                            return Err(Error::from_hresult(E_INVALIDARG));
                        }
                        if text != self.settings.path {
                            self.session = Session::default();
                            self.settings.path = text;
                        }
                    }
                    "recordingsessionid" => {
                        let id = if text.is_empty() {
                            None
                        } else {
                            Some(GUID::try_from(text.as_str())?)
                        };
                        if self.settings.id != id {
                            self.session = Session::default();
                            self.settings.id = id;
                        }
                    }
                    "recordingpipename" => {
                        let pipe = strip_pipe_prefix(&text);
                        if pipe.contains(['\\', '/', ':']) || 240 < pipe.encode_utf16().count() {
                            return Err(Error::from_hresult(E_INVALIDARG));
                        }
                        self.settings.pipe = pipe.to_owned();
                    }
                    _ => return Err(Error::from_hresult(E_INVALIDARG)),
                }
            }
        }
        Ok(())
    }

    pub(super) fn error(&self) -> HRESULT {
        HRESULT(self.failure.load(Ordering::Acquire))
    }

    pub(super) fn fail(&mut self, code: HRESULT) {
        self.failure.store(code.0, Ordering::Release);
        let _ = self.end_session();
    }

    pub(super) fn end_session(&mut self) -> Result<()> {
        let result = self.stop();
        self.disarm();
        result
    }

    fn disarm(&mut self) {
        self.settings.video = false;
        self.settings.dump = false;
        self.session = Session::default();
    }

    pub(super) fn set_output(&mut self, video: bool, enabled: bool) -> Result<()> {
        let previous = if video { self.settings.video } else { self.settings.dump };
        if previous == enabled {
            return self.error().ok();
        }
        if video && enabled {
            xmf::Api::load()?;
        }
        self.stop()?;
        if video {
            self.settings.video = enabled;
        } else {
            self.settings.dump = enabled;
        }
        if enabled {
            self.failure.store(0, Ordering::Release);
        }
        Ok(())
    }

    pub(super) fn submit(
        &mut self,
        id: GUID,
        width: u16,
        height: u16,
        update_region: Option<InclusiveRectangle>,
        pixels: &[u8],
    ) -> Result<()> {
        self.error().ok()?;
        if self.worker.is_none() {
            let settings = self.settings.clone();
            let failure = Arc::clone(&self.failure);
            let (frames, receiver) = std_mpsc::sync_channel(2);
            let mut session = core::mem::take(&mut self.session);
            let thread = thread::Builder::new()
                .name("ironrdpax-recording".to_owned())
                .spawn(move || {
                    if let Err(error) = session.run(&settings, &settings.session_id(id), receiver) {
                        let code = error
                            .raw_os_error()
                            .map_or(E_FAIL, |value| HRESULT::from_win32(value as u32));
                        failure.store(code.0, Ordering::Release);
                        tracing::error!(error = code.0, "ActiveX recording output failed");
                    }
                    session
                })
                .map_err(|_| Error::from_hresult(E_FAIL))?;
            self.worker = Some(Worker { frames, thread });
        }
        let worker = self.worker.as_ref().ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(pixels.len())
            .map_err(|_| Error::from_hresult(E_OUTOFMEMORY))?;
        bytes.extend_from_slice(pixels);
        let (update_pos, update_size) = match update_region {
            Some(region)
                if region.left <= region.right
                    && region.top <= region.bottom
                    && region.right < width
                    && region.bottom < height =>
            {
                (
                    (region.left, region.top),
                    (region.right - region.left + 1, region.bottom - region.top + 1),
                )
            }
            _ => ((0, 0), (width, height)),
        };
        let sample = Sample {
            size: (width, height),
            update_pos,
            update_size,
            pixels: bytes,
            time: Instant::now(),
        };
        match worker.frames.try_send(sample) {
            Ok(()) => Ok(()),
            Err(std_mpsc::TrySendError::Full(_)) if !self.settings.dump => {
                tracing::trace!("Skipping video frame while the encoder is busy");
                Ok(())
            }
            Err(_) => Err(Error::from_hresult(E_FAIL)),
        }
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(Worker { frames, thread }) = self.worker.take() {
            drop(frames);
            match thread.join() {
                Ok(session) => self.session = session,
                Err(_) => self.failure.store(E_FAIL.0, Ordering::Release),
            }
            if let Err(error) = self.error().ok() {
                // A partial segment does not establish ownership of an existing manifest.
                self.disarm();
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::error!(error = error.code().0, "Unable to stop ActiveX recording");
        }
    }
}

#[derive(Default)]
struct Session {
    first: Option<Instant>,
    frame_number: u64,
    segments: Vec<Segment>,
}

struct Segment {
    start: u64,
    duration: u64,
}

fn unix_time() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

impl Session {
    fn run(&mut self, settings: &Settings, id: &str, frames: std_mpsc::Receiver<Sample>) -> io::Result<()> {
        let files = settings.pipe.is_empty();
        let dir = if settings.dump || files {
            settings.directory(id)?
        } else {
            PathBuf::new()
        };
        let mut metadata = if settings.dump {
            let path = dir.join("frame_meta.psv");
            let file = if self.frame_number == 0 {
                let mut file = File::create_new(path)?;
                writeln!(file, "FrameTime|FrameSize|FrameFile|UpdatePos|UpdateSize")?;
                file
            } else {
                File::options().append(true).open(path)?
            };
            Some(file)
        } else {
            None
        };
        let mut video = None;
        while let Some(mut frame) = next_frame(&frames, video.as_mut())? {
            if let Some(metadata) = &mut metadata {
                let timestamp = frame
                    .time
                    .duration_since(*self.first.get_or_insert(frame.time))
                    .as_millis();
                let name = format!("frame_{:04}.bmp", self.frame_number);
                write_bitmap(&dir.join(&name), &frame)?;
                let (width, height) = frame.size;
                let (update_x, update_y) = frame.update_pos;
                let (update_width, update_height) = frame.update_size;
                writeln!(
                    metadata,
                    "{timestamp}|{width}x{height}|{name}|{update_x}x{update_y}|{update_width}x{update_height}"
                )?;
                metadata.flush()?;
                self.frame_number += 1;
            }
            if !settings.video {
                continue;
            }
            if video.as_ref().is_some_and(|encoder| encoder.size != frame.size)
                && let Some(encoder) = video.take()
            {
                self.finish(encoder, files, &dir, id)?;
            }
            if video.is_none() {
                let output: Box<dyn io::Write> = if files {
                    Box::new(File::create_new(
                        dir.join(format!("recording-{}.webm", self.segments.len())),
                    )?)
                } else {
                    Box::new(Pipe::connect(&settings.pipe)?)
                };
                video = Some(
                    xmf::Encoder::new(frame.size, settings.quality, settings.fps, output)
                        .map_err(|_| io::Error::other("unable to initialize XMF"))?,
                );
                if files {
                    self.segments.push(Segment {
                        start: unix_time()?,
                        duration: 0,
                    });
                }
            }
            if let Some(encoder) = &mut video {
                encoder.update(&mut frame.pixels)?;
            }
        }
        if let Some(encoder) = video {
            self.finish(encoder, files, &dir, id)?;
        }
        Ok(())
    }

    fn finish(&mut self, encoder: xmf::Encoder, files: bool, dir: &Path, id: &str) -> io::Result<()> {
        encoder.finish()?;
        if !files {
            return Ok(());
        }
        let last = self.segments.last_mut().ok_or(io::ErrorKind::InvalidData)?;
        last.duration = unix_time()?.saturating_sub(last.start);
        let path = dir.join("recording.json");
        let mut file = if self.segments.len() == 1 {
            File::create_new(path)?
        } else {
            File::options().write(true).open(path)?
        };
        let duration: u64 = self.segments.iter().map(|segment| segment.duration).sum();
        let start = self.segments[0].start;
        // The only string inputs are a formatted GUID and generated numeric file names.
        write!(
            file,
            r#"{{"sessionId":"{id}","startTime":{start},"duration":{duration},"files":["#
        )?;
        for (index, segment) in self.segments.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            write!(
                file,
                r#"{separator}{{"fileName":"recording-{index}.webm","startTime":{},"duration":{}}}"#,
                segment.start, segment.duration
            )?;
        }
        writeln!(file, "]}}")?;
        let end = file.stream_position()?;
        file.set_len(end)
    }
}

fn next_frame(frames: &std_mpsc::Receiver<Sample>, encoder: Option<&mut xmf::Encoder>) -> io::Result<Option<Sample>> {
    if let Some(encoder) = encoder {
        match frames.recv_timeout(encoder.timeout()) {
            Ok(frame) => return Ok(Some(frame)),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(std_mpsc::RecvTimeoutError::Timeout) => encoder.flush_pending()?,
        }
    }
    // Once the pending update is encoded, there is no deadline until another frame arrives.
    Ok(frames.recv().ok())
}

fn write_bitmap(path: &Path, frame: &Sample) -> io::Result<()> {
    const INFO_SIZE: u32 = 40; // BITMAPINFOHEADER
    const PIXEL_OFFSET: u32 = 14 /* BITMAPFILEHEADER */ + INFO_SIZE;

    let (width, height) = frame.size;
    let image_size = u32::try_from(frame.pixels.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let size = image_size
        .checked_add(PIXEL_OFFSET)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut header = [0u8; PIXEL_OFFSET as usize];
    header[..2].copy_from_slice(b"BM"); // bfType
    header[2..6].copy_from_slice(&size.to_le_bytes()); // bfSize
    header[10..14].copy_from_slice(&PIXEL_OFFSET.to_le_bytes()); // bfOffBits
    header[14..18].copy_from_slice(&INFO_SIZE.to_le_bytes()); // biSize
    header[18..22].copy_from_slice(&i32::from(width).to_le_bytes()); // biWidth
    header[22..26].copy_from_slice(&(-i32::from(height)).to_le_bytes()); // biHeight (top-down)
    header[26..28].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    header[28..30].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
    header[34..38].copy_from_slice(&image_size.to_le_bytes()); // biSizeImage
    let mut file = File::create_new(path)?;
    file.write_all(&header)?;
    file.write_all(&frame.pixels)
}

fn strip_pipe_prefix(value: &str) -> &str {
    const PREFIX: &str = r"\\.\pipe\";
    value
        .split_at_checked(PREFIX.len())
        .filter(|(head, _)| head.eq_ignore_ascii_case(PREFIX))
        .map_or(value, |(_, tail)| tail)
}

struct Pipe(File);

impl Pipe {
    fn connect(name: &str) -> io::Result<Self> {
        File::options()
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(format!(r"\\.\pipe\{name}"))
            .map(Self)
    }
}

impl io::Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let handle = HANDLE(self.0.as_raw_handle());
        let mut operation = OVERLAPPED::default();
        let mut written = 0;
        // The recording worker issues one write at a time, so the pipe handle itself signals completion.
        // A queued write is not a completed write, even for the last WebM chunk.
        unsafe {
            if let Err(error) = WriteFile(handle, Some(buf), None, Some(&raw mut operation))
                && error.code() != HRESULT::from_win32(ERROR_IO_PENDING.0)
            {
                return Err(error.into());
            }
            if let Err(error) = GetOverlappedResultEx(handle, &raw const operation, &mut written, 2000, false) {
                // Cancellation can race completion; keep both borrowed buffers alive until Windows releases them.
                let _ = CancelIoEx(handle, Some(&raw const operation));
                let _ = GetOverlappedResult(handle, &raw const operation, &mut written, true);
                if error.code() == HRESULT::from_win32(WAIT_TIMEOUT.0) {
                    return Err(io::Error::from_raw_os_error(ERROR_TIMEOUT.0 as i32));
                }
                return Err(error.into());
            }
        }
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;
    use tokio::net::windows::named_pipe::ServerOptions;

    use super::*;

    #[test]
    fn recording_pipe_name_strips_local_pipe_prefix() {
        // oracle: reference MsRdpEx accepts either bare pipe names or \\.\pipe\<name>.
        let mut recorder = Recorder::default();
        let mut full = variant_bstr(r"\\.\pipe\rdm-recording-1".to_owned());
        recorder
            .configure("recordingpipename", &full)
            .expect("accept prefixed pipe name");
        free_owned_bstr_variant(&mut full);
        assert_eq!(recorder.settings.pipe, "rdm-recording-1");
    }

    // oracle: regression https://github.com/Devolutions/IronRDP/pull/2872#issuecomment-7844040574
    #[test]
    fn msrdpex_pipe_waits_for_a_slow_reader_before_finishing() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let name = format!("ironrdpax-slow-{:?}", GUID::new().unwrap());
        let mut server = {
            let _guard = runtime.enter();
            ServerOptions::new()
                .in_buffer_size(4096)
                .create(format!(r"\\.\pipe\{name}"))
                .unwrap()
        };
        let payload = vec![0x5a; 1024 * 1024];
        let (finished, result) = std_mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut pipe = Pipe::connect(&name).unwrap();
                pipe.write_all(&payload).unwrap();
                pipe.flush().unwrap();
                finished.send(()).unwrap();
            });
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), server.connect())
                    .await
                    .unwrap()
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                let premature = result.try_recv().is_ok();
                let mut received = Vec::new();
                tokio::time::timeout(Duration::from_secs(5), server.read_to_end(&mut received))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!premature, "reported success while the last write was pending");
                assert_eq!(received.len(), payload.len());
                assert!(received == payload);
            });
        });
    }
}
