//! Real RDP sessions with a synthetic screen and a disposable pasteboard.

use std::io::BufReader;
use std::path::PathBuf;
use std::process::Stdio;

use ironrdp_server::{ConnectionPolicy, Credentials, RdpServer, TlsIdentityCtx};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep, timeout};

use super::*;
use crate::clipboard::MAX_MESSAGE_SIZE;
use crate::clipboard::tests::Board;
use crate::native::{Button, InputEvent};

const INITIAL: Geometry = Geometry {
    points: DesktopSize {
        width: 800,
        height: 600,
    },
    frame: DesktopSize {
        width: 800,
        height: 600,
    },
};
const RESIZED: Geometry = Geometry {
    points: DesktopSize {
        width: 512,
        height: 384,
    },
    frame: DesktopSize {
        width: 1024,
        height: 768,
    },
};

#[derive(Default)]
pub(super) struct Screen {
    resized: AtomicBool,
    waiting: Notify,
    release: Notify,
    pub(super) received: Notify,
    pub(super) posted: Mutex<Vec<InputEvent>>,
}

impl Screen {
    pub(super) fn geometry(&self) -> Geometry {
        if self.resized.load(Ordering::Acquire) {
            RESIZED
        } else {
            INITIAL
        }
    }

    pub(super) async fn capture(&self, width: u16, height: u16) -> Capture {
        let color = if width == RESIZED.frame.width {
            self.waiting.notify_one();
            self.release.notified().await;
            [0, 255, 0, 255]
        } else {
            [0, 0, 255, 255]
        };
        Capture {
            id: 1,
            width: width.into(),
            height: height.into(),
            bgra: color.repeat(usize::from(width) * usize::from(height)),
        }
    }
}

struct Agent {
    dir: PathBuf,
    address: String,
}

impl Agent {
    fn command(&self) -> Command {
        let exe = std::env::current_exe().unwrap();
        let binary = exe.parent().unwrap().parent().unwrap().join("ironrdp-agent");
        let mut command = Command::new(binary);
        command
            .kill_on_drop(true)
            .env("IRONRDP_AGENT_KNOWN_CERTIFICATES", self.dir.join("known-certificates"))
            .arg("--endpoint")
            .arg(self.dir.join("agent.sock"));
        command
    }

    async fn run(&self, args: &[&str]) -> String {
        output(self.command().args(args)).await
    }

    async fn connect(&self, password: &str) -> tokio::process::Child {
        let mut daemon = self
            .command()
            .args(["daemon", "start", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        while !self.dir.join("agent.sock").exists() {
            assert!(daemon.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(25)).await;
        }
        output(self.command().env("RDP_PASSWORD", password).args([
            "connect",
            "--server",
            &self.address,
            "--username",
            "loopback",
            "--no-prompt",
            "--no-auto-start",
            "--prop",
            "redirectclipboard:i:1",
        ]))
        .await;
        let status = self
            .run(&["wait-frame", "--after-frame", "0", "--timeout-ms", "8000"])
            .await;
        assert!(
            status.contains("state: Connected") && status.contains("800x600"),
            "{status}"
        );
        daemon
    }

    async fn disconnect(&self, mut daemon: tokio::process::Child) {
        self.run(&["disconnect"]).await;
        self.run(&["daemon", "stop"]).await;
        assert!(daemon.wait().await.unwrap().success());
    }

    async fn expect_text(&self, expected: &str) {
        timeout(Duration::from_secs(5), async {
            while self.run(&["clipboard-get"]).await.strip_suffix('\n') != Some(expected) {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("client did not receive expected pasteboard text");
    }

    async fn expect_frame(&self, size: DesktopSize, color: [u8; 3]) {
        let path = self.dir.join("frame.png");
        let mut last = None;
        timeout(Duration::from_secs(5), async {
            loop {
                self.run(&["screenshot", path.to_str().unwrap()]).await;
                let mut reader = png::Decoder::new(BufReader::new(std::fs::File::open(&path).unwrap()))
                    .read_info()
                    .unwrap();
                let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
                let image = reader.next_frame(&mut pixels).unwrap();
                assert_eq!(image.color_type, png::ColorType::Rgb);
                // Check every pixel's color, not the exact RGB values after lossy RemoteFX compression.
                let mismatch = pixels.chunks_exact(3).enumerate().find(|(_, pixel)| {
                    pixel
                        .iter()
                        .zip(color)
                        .any(|(&actual, expected)| actual >> 7 != expected >> 7)
                });
                if image.width == u32::from(size.width) && image.height == u32::from(size.height) && mismatch.is_none()
                {
                    return;
                }
                last = Some((image.width, image.height, mismatch.map(|(i, rgb)| (i, rgb.to_vec()))));
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {size:?} in {color:?}, last frame and first mismatch: {last:?}"));
    }
}

async fn output(command: &mut Command) -> String {
    let result = command
        .kill_on_drop(true)
        .output()
        .await
        .unwrap_or_else(|error| panic!("could not run {:?}: {error}", command.as_std().get_program()));
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    String::from_utf8(result.stdout).unwrap()
}

async fn copy(agent: &Agent, received: &mut mpsc::UnboundedReceiver<usize>, text: &str) {
    agent.run(&["clipboard-set", "--text", text]).await;
    // A rejected copy leaves no pasteboard change to wait for.
    let bytes = timeout(Duration::from_secs(5), received.recv())
        .await
        .expect("no clipboard response");
    assert_eq!(bytes, Some((text.encode_utf16().count() + 1) * 2));
}

async fn exercise_clipboard(agent: &Agent, board: &Board, received: &mut mpsc::UnboundedReceiver<usize>) {
    copy(agent, received, "client\r\n\u{1f422}").await;
    assert_eq!(board.read(), "client\n\u{1f422}");
    board.write("Mac\n\u{1f422}");
    agent.expect_text("Mac\r\n\u{1f422}").await;
    let largest = "a".repeat(524_287);
    copy(agent, received, &largest).await;
    assert!(
        board.read() == largest,
        "maximum-size copy did not reach the pasteboard"
    );
    let too_large = "b".repeat(524_288);
    copy(agent, received, &too_large).await;
    assert!(board.read() == largest, "oversize response replaced local text");
    copy(agent, received, "client after limit").await;
    assert_eq!(board.read(), "client after limit");
    board.write(&largest);
    agent.expect_text(&largest).await;
    board.write(&too_large);
    agent.expect_text("(empty)").await;
    // Complete another exchange so a transient empty cache cannot hide an oversized reply.
    copy(agent, received, "client sync").await;
    assert!(agent.run(&["clipboard-get"]).await.trim() == "(empty)");
    board.write("after limit");
    agent.expect_text("after limit").await;
}

async fn exercise_resize(agent: &Agent, screen: &Screen) {
    agent.expect_frame(INITIAL.frame, [255, 0, 0]).await;
    screen.resized.store(true, Ordering::Release);
    timeout(Duration::from_secs(5), screen.waiting.notified())
        .await
        .expect("no capture after resize");
    agent.run(&["mouse-move", "--x", "642", "--y", "246"]).await;
    timeout(Duration::from_secs(3), screen.received.notified())
        .await
        .expect("no pointer event during reactivation");
    assert!(screen.posted.lock().unwrap().is_empty());
    screen.release.notify_one();
    agent.expect_frame(RESIZED.frame, [0, 255, 0]).await;
    agent.run(&["mouse-move", "--x", "802", "--y", "444"]).await;
    agent
        .run(&["mouse-button", "--button", "left", "--pressed", "true"])
        .await;
    agent
        .run(&["mouse-button", "--button", "left", "--pressed", "false"])
        .await;
    timeout(Duration::from_secs(3), async {
        while !screen.posted.lock().unwrap().contains(&InputEvent::Button {
            x: 401.0,
            y: 222.0,
            button: Button::Left,
            pressed: true,
        }) {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("resized click was not mapped to logical points");
}

// oracle: reference ironrdp-agent decoded frames and clipboard, AppKit named pasteboard, and 2:1 display geometry
#[tokio::test]
#[ignore = "requires a built debug ironrdp-agent, OpenSSL and an interactive macOS login"]
async fn agent_loopback() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    output(
        Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=IP:127.0.0.1",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-keyout",
            ])
            .arg(&key)
            .arg("-out")
            .arg(&cert),
    )
    .await;
    let fingerprint = output(
        Command::new("openssl")
            .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
            .arg(&cert),
    )
    .await;
    let password = output(Command::new("openssl").args(["rand", "-hex", "16"])).await;
    let identity = TlsIdentityCtx::init_from_paths(&cert, &key).unwrap();
    let board = Board::new();
    let (tx, mut received) = mpsc::unbounded_channel();
    board.write("not shared");
    let screen = Arc::new(Screen::default());
    let mut desktop = Desktop::with_geometry(
        1,
        DesktopOptions {
            native_pixels: true,
            show_cursor: true,
        },
        INITIAL,
    );
    desktop.screen = Some(Arc::clone(&screen));
    let mut server = RdpServer::builder()
        .with_addr(([127, 0, 0, 1], 0))
        .with_hybrid(identity.make_acceptor().unwrap(), identity.pub_key)
        .with_input_handler(desktop.clone())
        .with_display_handler(desktop.clone())
        .with_connection_handler(Some(Box::new(desktop)))
        .with_cliprdr_factory(Some(board.factory(tx)))
        .with_max_static_channel_message_size(MAX_MESSAGE_SIZE)
        .with_connection_policy(ConnectionPolicy::Reject)
        .build();
    server.set_credentials(Some(Credentials {
        username: "loopback".into(),
        password: password.trim().into(),
        domain: None,
    }));
    let handle = server.handle().clone();
    let client = async {
        let agent = Agent {
            dir: dir.path().to_owned(),
            address: handle.local_addr().await.unwrap().unwrap().to_string(),
        };
        agent
            .run(&[
                "cert",
                "trust",
                &agent.address,
                fingerprint.trim().split_once('=').unwrap().1,
            ])
            .await;
        let first = agent.connect(password.trim()).await;
        exercise_clipboard(&agent, &board, &mut received).await;
        agent.disconnect(first).await;

        board.write("between sessions");
        let second = agent.connect(password.trim()).await;
        exercise_resize(&agent, &screen).await;
        assert_eq!(agent.run(&["clipboard-get"]).await.trim(), "(empty)");
        assert_eq!(board.read(), "between sessions");
        copy(&agent, &mut received, "new session").await;
        assert_eq!(board.read(), "new session");
        board.write("new reply");
        agent.expect_text("new reply").await;
        agent.disconnect(second).await;
    };
    tokio::select! {
        result = server.run() => panic!("listener stopped: {result:?}"),
        result = timeout(Duration::from_secs(60), client) => result.expect("loopback session timed out"),
    }
}
