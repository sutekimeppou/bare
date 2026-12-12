use super::{OUTPUT_LIMIT, append_line};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    clipped: bool,
    boundary: Option<usize>,
}
impl Buffer {
    fn push(&mut self, input: &[u8]) {
        let keep = input.len().min(OUTPUT_LIMIT - self.bytes.len());
        self.bytes.extend_from_slice(&input[..keep]);
        self.clipped |= keep < input.len();
    }

    fn take(&mut self, finished: bool) -> String {
        // Python continues after yield_control(), even before the observer wakes.
        // Keep bytes following the marker for the next wait.
        let mut bytes = std::mem::take(&mut self.bytes);
        if let Some(end) = self.boundary.take()
            && !finished
        {
            self.bytes = bytes.split_off(end);
        }
        // A yield can split a UTF-8 character across observations.
        if !finished
            && !self.clipped
            && let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            self.bytes.splice(..0, bytes.split_off(error.valid_up_to()));
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if self.bytes.is_empty() && std::mem::take(&mut self.clipped) {
            append_line(&mut text, "[Output clipped after 24 KiB]");
        }
        text
    }
}

#[derive(Default)]
pub struct Capture {
    stdout: Mutex<Buffer>,
    stderr: Mutex<Buffer>,
    pub yielded: Notify,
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

    // Send the yield signal in-band so it never overtakes preceding stdout.
    // Keep at most one partial marker across reads, even for clipped output.
    pub(super) async fn collect(
        self: Arc<Self>,
        mut reader: impl AsyncRead + Unpin,
        marker: Option<String>,
    ) {
        let stdout = marker.is_some();
        let mut pending = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let read = match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => {
                    pending.extend_from_slice(b"\n[Could not read remaining output]");
                    break;
                }
            };
            let Some(marker) = &marker else {
                self.buffer(false).push(&buf[..read]);
                continue;
            };
            pending.extend_from_slice(&buf[..read]);
            let mut start = 0;
            loop {
                let Some(offset) = pending[start..].iter().position(|b| *b == 0) else {
                    self.buffer(true).push(&pending[start..]);
                    pending.clear();
                    break;
                };
                let pos = start + offset;
                self.buffer(true).push(&pending[start..pos]);
                if pending[pos..].starts_with(marker.as_bytes()) {
                    start = pos + marker.len();
                    let mut stdout = self.buffer(true);
                    let end = stdout.bytes.len();
                    if stdout.boundary.is_none() {
                        stdout.boundary = Some(end);
                        self.yielded.notify_one();
                    }
                } else if marker.as_bytes().starts_with(&pending[pos..]) {
                    pending.drain(..pos);
                    break;
                } else {
                    self.buffer(true).push(&[0]);
                    start = pos + 1;
                }
            }
        }
        self.buffer(stdout).push(&pending);
    }
}

pub(super) async fn finish(mut task: JoinHandle<()>) {
    if timeout(Duration::from_secs(1), &mut task).await.is_err() {
        task.abort();
    }
}
