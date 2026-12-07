//! Measures how quickly ironrdp-browser turns client input into frames.
//!
//! Connects like mstsc does (EGFX with AVC420) at 1920x1080 to a server showing `perf.html`, then runs each
//! scenario in turn. For each it prints `BEGIN <name>` and `END <name>` (so the driver can sample the server's CPU
//! time) followed by `RESULT <json>` with the frame rate, frame intervals and input-to-frame latencies.
//!
//! Usage: `rdp-perf-fixture <port> <der-certificate>`, with the password in `RDP_PERF_PASSWORD`.

use std::cell::RefCell;
use std::io::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_client::h264::H264DecoderFactory;
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpInputSender, RdpOutputEvent};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;

const WIDTH: u16 = 1920;
const HEIGHT: u16 = 1080;
/// Height of the browser's own toolbar above the page.
const CHROME: u16 = 88;

/// Times at which the client received a frame whose pixels differ from the previous one.
#[derive(Default)]
struct Frames {
    changed: Vec<Instant>,
    last_hash: u64,
    first: bool,
}

fn hash(buffer: &[u32]) -> u64 {
    buffer.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &px| {
        (h ^ u64::from(px)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn mouse(input: &RdpInputSender, flags: PointerFlags, wheel: i16, x: u16, y: u16) {
    let event = FastPathInputEvent::MouseEvent(MousePdu {
        flags,
        number_of_wheel_rotation_units: wheel,
        x_position: x,
        y_position: y,
    });
    let _ = input.try_send(RdpInputEvent::FastPath([event].into_iter().collect()));
}

fn click(input: &RdpInputSender, x: u16, y: u16) {
    mouse(input, PointerFlags::MOVE, 0, x, y);
    mouse(input, PointerFlags::LEFT_BUTTON | PointerFlags::DOWN, 0, x, y);
    mouse(input, PointerFlags::LEFT_BUTTON, 0, x, y);
}

fn key(input: &RdpInputSender, character: u16) {
    let down = FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), character);
    let up = FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, character);
    let _ = input.try_send(RdpInputEvent::FastPath([down, up].into_iter().collect()));
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index]
}

fn summary(values: &mut [f64]) -> String {
    values.sort_by(f64::total_cmp);
    format!(
        "{{\"count\":{},\"p50\":{:.1},\"p95\":{:.1},\"max\":{:.1}}}",
        values.len(),
        percentile(values, 0.5),
        percentile(values, 0.95),
        values.last().copied().unwrap_or(f64::NAN)
    )
}

/// Reports the frames received between `start` and `end`, and for each input time the delay until the next frame.
fn report(name: &str, frames: &Frames, start: Instant, end: Instant, inputs: &[Instant]) {
    let window: Vec<Instant> = frames
        .changed
        .iter()
        .copied()
        .filter(|t| (start..end).contains(t))
        .collect();
    let mut intervals: Vec<f64> = window
        .windows(2)
        .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
        .collect();
    let mut latencies = Vec::new();
    let mut unanswered = 0;
    for &sent in inputs {
        match frames.changed.iter().find(|&&t| t > sent) {
            Some(&t) => latencies.push((t - sent).as_secs_f64() * 1000.0),
            None => unanswered += 1,
        }
    }
    let seconds = (end - start).as_secs_f64();
    println!(
        "RESULT {{\"scenario\":\"{name}\",\"seconds\":{seconds:.2},\"frames\":{},\"fps\":{:.1},\"interval_ms\":{},\"latency_ms\":{},\"unanswered\":{unanswered}}}",
        window.len(),
        window.len() as f64 / seconds,
        summary(&mut intervals),
        summary(&mut latencies),
    );
    let _ = std::io::stdout().flush();
}

fn marker(text: &str) {
    println!("{text}");
    let _ = std::io::stdout().flush();
}

async fn run_scenarios(input: RdpInputSender, frames: Rc<RefCell<Frames>>) {
    let sleep = |ms: u64| tokio::time::sleep(Duration::from_millis(ms));
    // Park the pointer over plain text and let the page settle.
    mouse(&input, PointerFlags::MOVE, 0, 900, 700);
    sleep(3000).await;

    let scenario = |name: &'static str| {
        marker(&format!("BEGIN {name}"));
        Instant::now()
    };
    let finish = |name: &str, start: Instant, inputs: &[Instant]| {
        let end = Instant::now();
        marker(&format!("END {name}"));
        report(name, &frames.borrow(), start, end, inputs);
    };

    let start = scenario("idle");
    sleep(4000).await;
    finish("idle", start, &[]);

    // Focus the text field; its caret blinks about twice a second.
    click(&input, 312, CHROME + 28);
    sleep(1000).await;
    let start = scenario("caret");
    sleep(4000).await;
    finish("caret", start, &[]);

    let start = scenario("typing");
    let mut inputs = Vec::new();
    for i in 0..100u16 {
        inputs.push(Instant::now());
        key(&input, u16::from(b'a') + i % 26);
        sleep(50).await;
    }
    sleep(500).await;
    finish("typing", start, &inputs);

    // Wheel at 30 Hz: down for half the time, then back up.
    mouse(&input, PointerFlags::MOVE, 0, 900, 700);
    sleep(500).await;
    let start = scenario("scroll");
    let mut inputs = Vec::new();
    for i in 0..150 {
        inputs.push(Instant::now());
        if i < 75 {
            mouse(
                &input,
                PointerFlags::VERTICAL_WHEEL | PointerFlags::WHEEL_NEGATIVE,
                -120,
                900,
                700,
            );
        } else {
            mouse(&input, PointerFlags::VERTICAL_WHEEL, 120, 900, 700);
        }
        sleep(33).await;
    }
    sleep(500).await;
    finish("scroll", start, &inputs);
    sleep(1000).await;

    click(&input, 750, CHROME + 28);
    mouse(&input, PointerFlags::MOVE, 0, 900, 700);
    sleep(1000).await;
    let start = scenario("small-animation");
    sleep(4000).await;
    finish("small-animation", start, &[]);

    click(&input, 870, CHROME + 28);
    mouse(&input, PointerFlags::MOVE, 0, 900, 700);
    sleep(1000).await;
    let start = scenario("medium-animation");
    sleep(4000).await;
    finish("medium-animation", start, &[]);

    input.request_close();
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().context("missing RDP port")?.parse()?;
    let certificate = std::fs::read(args.next().context("missing DER certificate")?)?;
    ensure!(args.next().is_none(), "unexpected arguments");
    let expected_endpoint = format!("127.0.0.1:{port}");

    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("127.0.0.1", port))
        .with_username("browser")
        .with_password(std::env::var("RDP_PERF_PASSWORD").context("RDP_PERF_PASSWORD is not set")?)
        .with_credssp(true)
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("perf")
        .with_desktop_width(WIDTH)
        .with_desktop_height(HEIGHT)
        .with_certificate_validation(ironrdp_tls::CertificateValidation::Strict)
        .with_certificate_validation_callback(Arc::new(move |actual, endpoint, _| {
            endpoint == expected_endpoint && actual == certificate
        }))
        .with_h264_decoder(Some(H264DecoderFactory::openh264()))
        .build()
        .context("build RDP client config")?;
    let (output_tx, mut output_rx) = output_channel(64);
    let client = RdpClient::new(config, output_tx);
    let input = client.input_sender();
    let frames = Rc::new(RefCell::new(Frames::default()));

    tokio::task::LocalSet::new()
        .run_until(async move {
            let client_task = tokio::task::spawn_local(client.run());
            let deadline = tokio::time::sleep(Duration::from_secs(120));
            tokio::pin!(deadline);
            let mut scenarios = None;
            loop {
                tokio::select! {
                    () = &mut deadline => {
                        input.request_close();
                        anyhow::bail!("perf fixture timed out");
                    }
                    event = output_rx.recv() => {
                        match event.context("RDP client event channel closed")? {
                            RdpOutputEvent::Image { buffer, width, height } => {
                                let now = Instant::now();
                                let mut state = frames.borrow_mut();
                                let h = hash(&buffer);
                                if !state.first || h != state.last_hash {
                                    state.first = true;
                                    state.last_hash = h;
                                    state.changed.push(now);
                                }
                                if scenarios.is_none() && width.get() == WIDTH && height.get() == HEIGHT {
                                    eprintln!("First {WIDTH}x{HEIGHT} frame received");
                                    scenarios = Some(tokio::task::spawn_local(
                                        run_scenarios(input.clone(), Rc::clone(&frames)),
                                    ));
                                }
                            }
                            RdpOutputEvent::ConnectionFailure(error) => anyhow::bail!("RDP connection failed: {error:?}"),
                            RdpOutputEvent::Terminated(result) => {
                                result.context("RDP client terminated with an error")?;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            client_task.await.context("RDP client task failed")?;
            ensure!(scenarios.is_some(), "never received a full-size frame");
            Ok(())
        })
        .await
}
