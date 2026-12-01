use core::time::Duration;
use std::io;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

pub(crate) struct Worker<P, C> {
    pub(crate) commands: mpsc::Sender<C>,
    pub(crate) thread: Option<JoinHandle<()>>,
    pub(crate) pending: Arc<Mutex<P>>,
}

impl<P: Default + Send + 'static, C: Send + 'static> Worker<P, C> {
    pub(crate) fn spawn(
        name: &str,
        run: impl FnOnce(mpsc::Receiver<C>, Arc<Mutex<P>>) + Send + 'static,
    ) -> io::Result<Self> {
        let pending = Arc::new(Mutex::new(P::default()));
        let worker_pending = Arc::clone(&pending);
        let (commands, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || run(receiver, worker_pending))?;
        Ok(Self {
            commands,
            thread: Some(thread),
            pending,
        })
    }
}

pub(crate) fn receive_while_failed<C>(
    commands: &mpsc::Receiver<C>,
    timeout: Duration,
    retry: impl FnOnce(),
) -> Result<Option<C>, mpsc::RecvError> {
    match commands.recv_timeout(timeout) {
        Ok(command) => {
            retry();
            Ok(Some(command))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            retry();
            Ok(None)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::sync::mpsc;

    use super::{Worker, receive_while_failed};

    // oracle: mutant reusing the pending state of a detached or timed-out worker.
    #[test]
    fn detached_worker_cannot_modify_replacement_pending_state() {
        let (release, released) = mpsc::sync_channel::<()>(0);
        let mut old = Worker::<u32, ()>::spawn("old-camera", move |_, pending| {
            released.recv().unwrap();
            *pending.lock().unwrap() = 99;
        })
        .unwrap();
        let old_thread = old.thread.take().unwrap();
        drop(old);

        let mut replacement = Worker::<u32, ()>::spawn("new-camera", |commands, _| {
            let _ = commands.recv();
        })
        .unwrap();
        *replacement.pending.lock().unwrap() = 7;
        release.send(()).unwrap();
        old_thread.join().unwrap();
        assert_eq!(*replacement.pending.lock().unwrap(), 7);
        drop(replacement.commands);
        replacement.thread.take().unwrap().join().unwrap();
    }

    // oracle: mutant restarting the retry timeout for each incoming command.
    #[test]
    fn failed_capture_retries_while_commands_keep_arriving() {
        let (commands, receiver) = mpsc::channel();
        for value in 0..3 {
            commands.send(value).unwrap();
        }
        let (uplink, output) = mpsc::sync_channel(1);
        uplink.send(0).unwrap();
        let mut pending = true;
        let mut retry = || {
            if pending && uplink.try_send(1).is_ok() {
                pending = false;
            }
        };
        assert_eq!(
            receive_while_failed(&receiver, Duration::from_secs(60), &mut retry).unwrap(),
            Some(0)
        );
        assert_eq!(output.try_recv(), Ok(0));
        assert_eq!(
            receive_while_failed(&receiver, Duration::from_secs(60), &mut retry).unwrap(),
            Some(1)
        );
        assert_eq!(output.try_recv(), Ok(1));
        assert_eq!(
            receive_while_failed(&receiver, Duration::from_secs(60), &mut retry).unwrap(),
            Some(2)
        );
        assert!(output.try_recv().is_err());
    }

    // oracle: mutant leaving a failed Sample Request unanswered when no commands arrive.
    #[test]
    fn failed_capture_retries_without_commands() {
        let (_commands, receiver) = mpsc::channel::<()>();
        let mut retried = false;
        assert_eq!(
            receive_while_failed(&receiver, Duration::ZERO, || retried = true).unwrap(),
            None
        );
        assert!(retried);
    }
}
