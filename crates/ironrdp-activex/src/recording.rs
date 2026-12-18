//! Only owned pixels and recording settings cross the apartment boundary.

use std::fs::{self, File};
use std::io::{self, Seek as _, Write as _};
use std::sync::atomic::AtomicI32;
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncWriteExt as _;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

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
                    "recordingpipename" if !text.contains(['\\', '/', ':']) && text.encode_utf16().count() <= 240 => {
                        self.settings.pipe = text;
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
        let _ = self.stop();
        self.settings.video = false;
        self.settings.dump = false;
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

    pub(super) fn submit(&mut self, id: GUID, width: u16, height: u16, pixels: &[u8]) -> Result<()> {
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
                        tracing::error!(code = code.0, "ActiveX recording output failed");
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
        let sample = Sample {
            size: (width, height),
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

    pub(super) fn stop(&mut self) -> Result<()> {
        if let Some(Worker { frames, thread }) = self.worker.take() {
            drop(frames);
            match thread.join() {
                Ok(session) => self.session = session,
                Err(_) => self.failure.store(E_FAIL.0, Ordering::Release),
            }
            if let Err(error) = self.error().ok() {
                // A partial segment does not establish ownership of an existing manifest.
                self.session = Session::default();
                self.settings.video = false;
                self.settings.dump = false;
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::error!(code = error.code().0, "Unable to stop ActiveX recording");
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
        let mut video: Option<xmf::Encoder> = None;
        for mut frame in frames {
            if let Some(metadata) = &mut metadata {
                let timestamp = frame
                    .time
                    .duration_since(*self.first.get_or_insert(frame.time))
                    .as_millis();
                let name = format!("frame_{:04}.bmp", self.frame_number);
                write_bitmap(&dir.join(&name), &frame)?;
                let (width, height) = frame.size;
                writeln!(metadata, "{timestamp}|{width}x{height}|{name}|0x0|{width}x{height}")?;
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

fn write_bitmap(path: &Path, frame: &Sample) -> io::Result<()> {
    let (width, height) = frame.size;
    let size = u32::try_from(frame.pixels.len())
        .ok()
        .and_then(|n| n.checked_add(54))
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut header = [0u8; 54];
    header[..2].copy_from_slice(b"BM");
    header[2..6].copy_from_slice(&size.to_le_bytes());
    header[10..14].copy_from_slice(&54u32.to_le_bytes());
    header[14..18].copy_from_slice(&40u32.to_le_bytes());
    header[18..22].copy_from_slice(&i32::from(width).to_le_bytes());
    header[22..26].copy_from_slice(&(-i32::from(height)).to_le_bytes());
    header[26] = 1;
    header[28] = 32;
    let mut file = File::create_new(path)?;
    file.write_all(&header)?;
    file.write_all(&frame.pixels)
}

struct Pipe {
    client: NamedPipeClient,
    runtime: tokio::runtime::Runtime,
}

impl Pipe {
    fn connect(name: &str) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let client = {
            let _guard = runtime.enter();
            ClientOptions::new()
                .read(false)
                .write(true)
                .open(format!(r"\\.\pipe\{name}"))?
        };
        Ok(Self { client, runtime })
    }
}

impl io::Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), self.client.write_all(buf))
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
            Ok(buf.len())
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
