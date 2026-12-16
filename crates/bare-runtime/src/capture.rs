use super::{OUTPUT_LIMIT, append_line};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    clipped: bool,
}
impl Buffer {
    fn push(&mut self, input: &[u8]) {
        let keep = input.len().min(OUTPUT_LIMIT - self.bytes.len());
        self.bytes.extend_from_slice(&input[..keep]);
        self.clipped |= keep < input.len();
    }

    fn take(&mut self, finished: bool) -> String {
        let mut bytes = std::mem::take(&mut self.bytes);
        // Steering can split a UTF-8 character between the initial and final output.
        if !finished
            && !self.clipped
            && let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            self.bytes = bytes.split_off(error.valid_up_to());
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if std::mem::take(&mut self.clipped) {
            append_line(&mut text, "[Output clipped after 24 KiB]");
        }
        text
    }
}

#[derive(Default)]
pub struct Capture {
    stdout: Mutex<Buffer>,
    stderr: Mutex<Buffer>,
}

impl Capture {
    fn buffer(&self, stdout: bool) -> std::sync::MutexGuard<'_, Buffer> {
        let buf = if stdout { &self.stdout } else { &self.stderr };
        buf.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn preview(&self) -> String {
        let mut output = String::from_utf8_lossy(&self.buffer(true).bytes).into_owned();
        let errors = self.buffer(false);
        if !errors.bytes.is_empty() {
            append_line(&mut output, &String::from_utf8_lossy(&errors.bytes));
        }
        output
    }

    #[must_use]
    pub fn take(&self, finished: bool) -> String {
        let mut text = self.buffer(true).take(finished);
        let errors = self.buffer(false).take(finished);
        if !errors.is_empty() {
            append_line(&mut text, &format!("[stderr]\n{errors}"));
        }
        text
    }

    pub(super) async fn collect(self: Arc<Self>, mut reader: impl AsyncRead + Unpin, stdout: bool) {
        let mut buf = [0; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => self.buffer(stdout).push(&buf[..n]),
                Err(_) => {
                    self.buffer(stdout)
                        .push(b"\n[Could not read remaining output]");
                    break;
                }
            }
        }
    }
}

pub(super) async fn finish(mut task: JoinHandle<()>) {
    if timeout(Duration::from_secs(1), &mut task).await.is_err() {
        task.abort();
    }
}
