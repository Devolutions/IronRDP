#![allow(unused_crate_dependencies)] // False positives because there are both a library and a binary.
#![allow(clippy::print_stderr)]
#![allow(clippy::print_stdout)]

use core::num::{NonZeroU16, NonZeroUsize};
use core::time::Duration;
use std::io::Write as _;
use std::time::Instant;

use anyhow::Context as _;
use ironrdp::pdu::codecs::rfx::OperatingMode;
use ironrdp::pdu::rdp::capability_sets::{CmdFlags, EntropyBits, LargePointerSupportFlags};
use ironrdp::server::bench::encoder::{RemoteFxCodec, UpdateEncoder, UpdateEncoderCodecs};
use ironrdp::server::{BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RdpServerDisplayUpdates};
use tokio::fs::File;
use tokio::io::AsyncReadExt as _;
use tokio::time::sleep;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), anyhow::Error> {
    setup_logging()?;
    let mut args = pico_args::Arguments::from_env();

    if args.contains(["-h", "--help"]) {
        println!("Usage: perfenc [OPTIONS] <RGBX_INPUT_FILENAME>");
        println!();
        println!("Measure the performance of the IronRDP server encoder, given a raw RGBX video input file.");
        println!();
        println!("Options:");
        println!("  --width <WIDTH>      Width of the display (default: 3840)");
        println!("  --height <HEIGHT>    Height of the display (default: 2400)");
        println!("  --codec <CODEC>      Codec to use (default: remotefx)");
        println!("                        Valid values: qoi, qoiz, remotefx, bitmap, none");
        println!("  --fps <FPS>          Frames per second (default: none)");
        std::process::exit(0);
    }

    let width = args.opt_value_from_str("--width")?.unwrap_or(3840);
    let height = args.opt_value_from_str("--height")?.unwrap_or(2400);
    let codec = args.opt_value_from_str("--codec")?.unwrap_or_else(OptCodec::default);
    let fps = args.opt_value_from_str("--fps")?.unwrap_or(0);

    let filename: String = args.free_from_str().context("missing RGBX input filename")?;
    let file = File::open(&filename)
        .await
        .with_context(|| format!("Failed to open file: {filename}"))?;

    let mut flags = CmdFlags::all();
    let mut update_codecs = UpdateEncoderCodecs::new();

    match codec {
        OptCodec::RemoteFX => update_codecs.set_remotefx_codec(Some((
            EntropyBits::Rlgr3,
            0,
            RemoteFxCodec::RemoteFx,
            OperatingMode::empty(),
        ))),
        OptCodec::Bitmap => {
            flags -= CmdFlags::SET_SURFACE_BITS;
        }
        OptCodec::None => {}
        #[cfg(feature = "qoi")]
        OptCodec::Qoi => update_codecs.set_qoi(Some(0)),
        #[cfg(feature = "qoiz")]
        OptCodec::QoiZ => update_codecs.set_qoiz(Some(0)),
    };

    // u16::MAX / LargePointerSupportFlags::all(): this benchmark replays a fixed update
    // file and isn't exercising the client capability gates, so don't let a
    // no-capability default silently start dropping any pointer updates the replay
    // file happens to contain.
    let mut encoder = UpdateEncoder::new(
        DesktopSize { width, height },
        flags,
        update_codecs,
        8 * 1024 * 1024,
        u16::MAX,
        u16::MAX,
        LargePointerSupportFlags::all(),
    )
    .context("failed to initialize update encoder")?;

    let mut total_raw = 0u64;
    let mut total_enc = 0u64;
    let mut n_updates = 0u64;
    let mut updates = DisplayUpdates::new(file, DesktopSize { width, height }, fps);
    while let Some(up) = updates.next_update().await? {
        if let DisplayUpdate::Bitmap(ref up) = up {
            total_raw += u64::try_from(up.data.len())?;
        } else {
            eprintln!("Invalid update");
            break;
        }
        let mut iter = encoder.update(up);
        loop {
            let Some(frag) = iter.next().await else {
                break;
            };
            let len = u64::try_from(frag?.data_len())?;
            total_enc += len;
        }
        n_updates += 1;
        print!(".");
        std::io::stdout().flush()?;
    }
    println!();

    #[expect(clippy::as_conversions, reason = "casting u64 to f64")]
    let ratio = total_enc as f64 / total_raw as f64;
    let percent = 100.0 - ratio * 100.0;
    println!("Encoder: {encoder:?}");
    println!("Nb updates: {n_updates:?}");
    println!(
        "Sum of bytes: {}/{} ({:.2}%)",
        bytesize::ByteSize(total_enc),
        bytesize::ByteSize(total_raw),
        percent,
    );
    Ok(())
}

struct DisplayUpdates {
    file: File,
    desktop_size: DesktopSize,
    fps: u64,
    last_update_time: Option<Instant>,
}

impl DisplayUpdates {
    fn new(file: File, desktop_size: DesktopSize, fps: u64) -> Self {
        Self {
            file,
            desktop_size,
            fps,
            last_update_time: None,
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for DisplayUpdates {
    async fn next_update(&mut self) -> ironrdp::server::ServerResult<Option<DisplayUpdate>> {
        use ironrdp::server::ServerErrorExt as _;

        let stride = self.desktop_size.width as usize * 4;
        let frame_size = stride * self.desktop_size.height as usize;
        let mut buf = vec![0u8; frame_size];
        // FIXME: AsyncReadExt::read_exact is not cancellation safe.
        self.file
            .read_exact(&mut buf)
            .await
            .map_err(|e| ironrdp::server::ServerError::io("read exact", e))?;

        let now = Instant::now();
        if let Some(last_update_time) = self.last_update_time {
            let elapsed = now - last_update_time;
            if self.fps > 0 && elapsed < Duration::from_millis(1000 / self.fps) {
                sleep(Duration::from_millis(
                    1000 / self.fps
                        - u64::try_from(elapsed.as_millis())
                            .map_err(|e| ironrdp::server::ServerError::custom("invalid `elapsed millis`", e))?,
                ))
                .await;
            }
        }
        self.last_update_time = Some(now);

        let up = DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(self.desktop_size.width)
                .ok_or_else(|| ironrdp::server::ServerError::reason("perfenc", "width cannot be zero"))?,
            height: NonZeroU16::new(self.desktop_size.height)
                .ok_or_else(|| ironrdp::server::ServerError::reason("perfenc", "height cannot be zero"))?,
            format: PixelFormat::RgbX32,
            data: buf.into(),
            stride: NonZeroUsize::new(stride)
                .ok_or_else(|| ironrdp::server::ServerError::reason("perfenc", "stride cannot be zero"))?,
        });
        Ok(Some(up))
    }
}

fn setup_logging() -> anyhow::Result<()> {
    use tracing::metadata::LevelFilter;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::prelude::*;

    let fmt_layer = tracing_subscriber::fmt::layer().compact();

    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .with_env_var("IRONRDP_LOG")
        .from_env_lossy();

    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(env_filter)
        .try_init()
        .context("failed to set tracing global subscriber")?;

    Ok(())
}

#[derive(Default)]
enum OptCodec {
    #[default]
    RemoteFX,
    Bitmap,
    None,
    #[cfg(feature = "qoi")]
    Qoi,
    #[cfg(feature = "qoiz")]
    QoiZ,
}

impl core::str::FromStr for OptCodec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "remotefx" => Ok(Self::RemoteFX),
            "bitmap" => Ok(Self::Bitmap),
            "none" => Ok(Self::None),
            #[cfg(feature = "qoi")]
            "qoi" => Ok(Self::Qoi),
            #[cfg(feature = "qoiz")]
            "qoiz" => Ok(Self::QoiZ),
            _ => anyhow::bail!("unknown codec: {s}"),
        }
    }
}
