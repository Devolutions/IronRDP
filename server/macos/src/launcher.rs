//! Mac Apps reports only applications it opened, over its private stdout pipe.

use core::time::Duration;
use std::process::Stdio;

use anyhow::{Context as _, ensure};
use ironrdp_rail::ExecutePdu;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::{PASSWORD_ENV, USERNAME_ENV};
use crate::controller::ControllerEvent;
use crate::native;

pub(crate) const BUNDLE_ID: &str = "com.devolutions.ironrdp.mac-apps";

pub(crate) struct Session {
    pub(crate) requests: mpsc::Sender<ExecutePdu>,
    task: tokio::task::JoinHandle<()>,
}

impl Session {
    pub(crate) fn new(tx: mpsc::Sender<ControllerEvent>, generation: u64, capacity: usize) -> Self {
        let (requests, rx) = mpsc::channel(capacity);
        let task = tokio::task::spawn_local(run(tx, generation, rx));
        Self { requests, task }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Do not process queued requests after disconnect, even if the helper is still starting.
        self.task.abort();
    }
}

struct Launcher {
    child: Child,
    output: Lines<BufReader<ChildStdout>>,
    pid: i32,
}

impl Launcher {
    async fn start() -> anyhow::Result<Self> {
        ensure!(native::console_active(), "console session is no longer active");
        let executable = std::env::current_exe()?;
        let contents = executable
            .ancestors()
            .nth(2)
            .filter(|dir| dir.ends_with("Contents"))
            .context("--publish-launcher requires the packaged server app")?;
        let path = contents.join("Helpers/Mac Apps.app/Contents/MacOS/Mac Apps");
        let mut child = Command::new(path)
            .env_remove(USERNAME_ENV)
            .env_remove(PASSWORD_ENV)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("start the packaged Mac Apps launcher")?;
        let pid = i32::try_from(child.id().context("missing Mac Apps PID")?)?;
        let mut output = BufReader::new(child.stdout.take().context("missing Mac Apps output")?).lines();
        let ready = tokio::time::timeout(Duration::from_secs(15), output.next_line()).await??;
        ensure!(
            ready.as_deref() == Some("ready") && native::is_running(pid, BUNDLE_ID) == Some(true),
            "Mac Apps did not start"
        );
        native::activate(pid)?;
        Ok(Self { child, output, pid })
    }

    async fn reopen(&mut self) -> anyhow::Result<i32> {
        let input = self.child.stdin.as_mut().context("missing Mac Apps input")?;
        input.write_all(b"show\n").await?;
        Ok(self.pid)
    }

    async fn selection(&mut self) -> anyhow::Result<Option<(i32, String)>> {
        let Some(line) = self.output.next_line().await? else {
            return Ok(None);
        };
        let (pid, bundle_id) = line.split_once('\t').context("invalid Mac Apps selection")?;
        Ok(Some((pid.parse()?, bundle_id.to_owned())))
    }
}

async fn run(tx: mpsc::Sender<ControllerEvent>, generation: u64, mut requests: mpsc::Receiver<ExecutePdu>) {
    let mut launcher: Option<Launcher> = None;
    loop {
        let request = if let Some(app) = &mut launcher {
            tokio::select! {
                request = requests.recv() => request,
                selected = app.selection() => {
                    match selected {
                        Ok(Some((pid, bundle_id))) => {
                            // Launch Services can report success before AppKit can identify the new process.
                            // Wait off the input loop and let the controller verify the identity at dispatch.
                            for _ in 0..10 {
                                if native::is_running(pid, &bundle_id).is_some() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                            let event = ControllerEvent::Selected { generation, pid, bundle_id };
                            if tx.send(event).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => launcher = None,
                        Err(error) => {
                            warn!(%error, "Cannot read Mac Apps selection");
                            launcher = None;
                        }
                    }
                    continue;
                }
            }
        } else {
            requests.recv().await
        };
        let Some(request) = request else {
            return;
        };
        let result = match &mut launcher {
            Some(app) => app.reopen().await,
            None => Launcher::start().await.map(|app| {
                let pid = app.pid;
                launcher = Some(app);
                pid
            }),
        };
        if result.is_err() {
            launcher = None;
        }
        let event = ControllerEvent::Launched {
            generation,
            request,
            bundle_id: BUNDLE_ID.to_owned(),
            result,
        };
        if tx.send(event).await.is_err() {
            return;
        }
    }
}
