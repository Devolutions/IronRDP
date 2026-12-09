//! Opt-in frame pipeline statistics, for measuring what a client such as mstsc experiences.
//!
//! With the `frame_stats` log target at debug level, such as `RUST_LOG=info,frame_stats=debug`, logs once a second
//! while frames flow how many paints CEF delivered, how long composing and encoding took, what went out over the
//! graphics pipeline, how long the client took to acknowledge and decode it, and how the encoder paced it. An idle
//! desktop logs nothing. With the target off, which is the default, every call returns at once.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_secs(1);
/// Frames older than this are dropped from the acknowledgement table, so a client that never acknowledges cannot grow it.
const ACK_HORIZON: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    Clear,
    Refine,
    Avc420,
}

#[derive(Default)]
struct Samples(Vec<u32>);

impl Samples {
    fn push(&mut self, value: Duration) {
        self.0.push(u32::try_from(value.as_micros()).unwrap_or(u32::MAX));
    }

    fn push_raw(&mut self, value: u32) {
        self.0.push(value);
    }

    /// p50/p95/max in milliseconds, or `-` when empty.
    fn summary(&mut self) -> String {
        if self.0.is_empty() {
            return "-".to_owned();
        }
        self.0.sort_unstable();
        let at = |q: f64| {
            let index = ((self.0.len() - 1) as f64 * q).round() as usize;
            f64::from(self.0[index]) / 1000.0
        };
        format!("{:.1}/{:.1}/{:.1}", at(0.5), at(0.95), at(1.0))
    }
}

#[derive(Default)]
struct Window {
    /// Keyboard, mouse, touch and pen events, by kind.
    inputs: [u32; 4],
    paints: u32,
    paint_pixels: u64,
    composes: u32,
    compose_pixels: u64,
    compose: Samples,
    frames: [u32; 3],
    pixels: [u64; 3],
    bytes: [u64; 3],
    encode: [Samples; 3],
    acks: u32,
    ack: Samples,
    queue_depth: u32,
    start_end: Samples,
    decode_render: Samples,
    backpressure: u32,
    convert: Samples,
    windows: [u32; 4],
    cycles: Samples,
}

impl Window {
    fn is_empty(&self) -> bool {
        self.inputs.iter().all(|&n| n == 0)
            && self.paints == 0
            && self.composes == 0
            && self.frames.iter().all(|&n| n == 0)
            && self.acks == 0
    }
}

struct Stats {
    started: Instant,
    window: Window,
    sent: HashMap<u32, Instant>,
}

fn stats() -> Option<&'static Mutex<Stats>> {
    static STATS: OnceLock<Option<Mutex<Stats>>> = OnceLock::new();
    STATS
        .get_or_init(|| {
            tracing::enabled!(target: "frame_stats", tracing::Level::DEBUG).then(|| {
                Mutex::new(Stats {
                    started: Instant::now(),
                    window: Window::default(),
                    sent: HashMap::new(),
                })
            })
        })
        .as_ref()
}

fn with(update: impl FnOnce(&mut Stats)) {
    let Some(stats) = stats() else {
        return;
    };
    let mut stats = stats.lock().expect("frame stats poisoned");
    update(&mut stats);
    flush_due(&mut stats);
}

fn flush_due(stats: &mut Stats) {
    let elapsed = stats.started.elapsed();
    if elapsed < PERIOD {
        return;
    }
    let mut window = std::mem::take(&mut stats.window);
    stats.started = Instant::now();
    let horizon = stats.started.checked_sub(ACK_HORIZON);
    stats.sent.retain(|_, at| horizon.is_none_or(|horizon| *at >= horizon));
    if window.is_empty() {
        return;
    }
    let seconds = elapsed.as_secs_f64();
    let fps = |n: u32| f64::from(n) / seconds;
    let [clear, refine, avc] = [0, 1, 2];
    tracing::debug!(
        target: "frame_stats",
        "input key {} mouse {} touch {} pen {} | paints {:.0}/s {:.1} Mpx | compose {:.0}/s {} ms {:.1} Mpx | clear {:.0}/s {} ms {:.1} Mpx {} KB | refine {:.0}/s {} ms {} KB | avc {:.0}/s {} ms (convert {} ms) {:.1} Mpx {} KB | {:.1} Mbit/s | ack {:.0}/s {} ms queue<={} KB | client start-end {} ms decode-render {} ms | backpressure {} | window 1/2/3: {}/{}/{} | lone cycle {} ms",
        window.inputs[0],
        window.inputs[1],
        window.inputs[2],
        window.inputs[3],
        fps(window.paints),
        window.paint_pixels as f64 / 1e6,
        fps(window.composes),
        window.compose.summary(),
        window.compose_pixels as f64 / 1e6,
        fps(window.frames[clear]),
        window.encode[clear].summary(),
        window.pixels[clear] as f64 / 1e6,
        window.bytes[clear] / 1024,
        fps(window.frames[refine]),
        window.encode[refine].summary(),
        window.bytes[refine] / 1024,
        fps(window.frames[avc]),
        window.encode[avc].summary(),
        window.convert.summary(),
        window.pixels[avc] as f64 / 1e6,
        window.bytes[avc] / 1024,
        window.bytes.iter().sum::<u64>() as f64 * 8.0 / 1e6 / seconds,
        fps(window.acks),
        window.ack.summary(),
        window.queue_depth / 1024,
        window.start_end.summary(),
        window.decode_render.summary(),
        window.backpressure,
        window.windows[1],
        window.windows[2],
        window.windows[3],
        window.cycles.summary(),
    );
}

/// The client sent an input event: 0 keyboard, 1 mouse, 2 touch, 3 pen.
pub(crate) fn input(kind: usize) {
    with(|stats| stats.window.inputs[kind.min(3)] += 1);
}

/// CEF delivered a paint of `pixels` changed pixels.
pub(crate) fn paint(pixels: u64) {
    with(|stats| {
        stats.window.paints += 1;
        stats.window.paint_pixels += pixels;
    });
}

/// The desktop was composed, changing `pixels` pixels.
pub(crate) fn compose(pixels: u64, took: Duration) {
    with(|stats| {
        stats.window.composes += 1;
        stats.window.compose_pixels += pixels;
        stats.window.compose.push(took);
    });
}

/// A frame went out over the graphics pipeline.
pub(crate) fn sent(frame_id: u32, codec: Codec, pixels: u64, bytes: u64, took: Duration) {
    with(|stats| {
        let index = codec as usize;
        stats.window.frames[index] += 1;
        stats.window.pixels[index] += pixels;
        stats.window.bytes[index] += bytes;
        stats.window.encode[index].push(took);
        stats.sent.insert(frame_id, Instant::now());
    });
}

/// Converting damage to I420 for H.264 took `took`.
pub(crate) fn convert(took: Duration) {
    with(|stats| stats.window.convert.push(took));
}

/// The encoder paced a frame with `window` frames allowed in flight.
pub(crate) fn window(window: u32) {
    with(|stats| stats.window.windows[(window as usize).min(3)] += 1);
}

/// A frame sent alone took `cycle` from encoding to acknowledgement.
pub(crate) fn cycle(cycle: Duration) {
    with(|stats| stats.window.cycles.push(cycle));
}

/// The client acknowledged a frame.
pub(crate) fn ack(frame_id: u32, queue_depth: u32) {
    with(|stats| {
        stats.window.acks += 1;
        stats.window.queue_depth = stats.window.queue_depth.max(queue_depth);
        if let Some(at) = stats.sent.remove(&frame_id) {
            stats.window.ack.push(at.elapsed());
        }
    });
}

/// The client reported, in microseconds, how long a frame took from its start to its end and from decoding to
/// rendering (MS-RDPEGFX 2.2.2.21).
pub(crate) fn qoe(start_end_us: u16, decode_render_us: u16) {
    with(|stats| {
        stats.window.start_end.push_raw(u32::from(start_end_us));
        stats.window.decode_render.push_raw(u32::from(decode_render_us));
    });
}

/// The encoder waited because the client had too many frames unacknowledged.
pub(crate) fn backpressure() {
    with(|stats| stats.window.backpressure += 1);
}

/// Logs the current window if it is due, so the last burst before the desktop settles is not lost.
pub(crate) fn tick() {
    with(|_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_reports_percentiles_in_milliseconds() {
        let mut samples = Samples::default();
        for value in [3000, 1000, 2000, 10_000] {
            samples.push_raw(value);
        }
        assert_eq!(samples.summary(), "3.0/10.0/10.0");
        assert_eq!(Samples::default().summary(), "-");
    }
}
