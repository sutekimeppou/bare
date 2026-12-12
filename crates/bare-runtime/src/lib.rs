#![expect(
    clippy::missing_errors_doc,
    reason = "Internal workspace APIs; repository policy excludes documentation"
)]
mod activity;
pub mod attachments;
mod python;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use std::{fs, io};

use anyhow::{Context, Result, ensure};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, setsid};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::attachments::{MAX_SOURCE_BYTES, data_url, read_file};

pub use self::python::{Cli as PythonCli, cli as python_cli};

const WORKER: &str = include_str!("worker.py");
const OUTPUT_LIMIT: usize = 24 * 1024;
const IMAGE_STAGING_LIMIT: usize = 72 * 1024 * 1024;
const ENCODED_IMAGE_LIMIT: usize = 16 * 1024 * 1024;
const STORE_VALUE_LIMIT: usize = 256 * 1024;
const STORE_TOTAL_LIMIT: usize = 1024 * 1024;
// The ASCII snapshot may use six bytes per UTF-16 code unit, plus JSON object
// syntax. Each value starts with an ASCII character, leaving room for its entry's syntax.
const STORE_SNAPSHOT_LIMIT: usize = STORE_TOTAL_LIMIT * 6 + 2;
const DEADLINE: Duration = Duration::from_secs(120);

pub struct ToolResult {
    pub summary: String,
    pub shell_count: Option<u64>,
    pub actions: Vec<crate::activity::Action>,
    pub detail: String,
    pub images: Vec<String>,
    pub mcp_calls: BTreeMap<String, usize>,
    pub python_store: Option<String>,
}

impl ToolResult {
    pub fn message(summary: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            shell_count: None,
            actions: Vec::new(),
            detail: detail.into(),
            images: Vec::new(),
            mcp_calls: BTreeMap::new(),
            python_store: None,
        }
    }

    #[must_use]
    pub fn output(&self, context: Option<&str>) -> Value {
        let mut text = if self.detail.is_empty() {
            self.summary.clone()
        } else {
            format!("{}\n{}", self.summary, self.detail)
        };
        if let Some(status) = context {
            text.push_str("\n\n");
            text.push_str(status);
        }
        if self.images.is_empty() {
            return Value::String(text);
        }

        let mut output = vec![json!({"type": "input_text", "text": text})];
        output.extend(
            self.images
                .iter()
                .map(|url| json!({"type": "input_image", "image_url": url, "detail": "auto"})),
        );
        Value::Array(output)
    }
}

pub async fn run(
    code: String,
    cwd: &Path,
    root: &Path,
    transcript: PathBuf,
    cancel: &CancellationToken,
    socket: Option<&Path>,
    python_store: Option<&str>,
) -> Result<ToolResult> {
    let interpreter = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Ok(ToolResult::message("Skipped Python", "Interrupted before execution."));
        }
        result = python::interpreter(root) => result?,
    };

    let artifacts = tempfile::tempdir()?;
    if let Some(snapshot) = python_store {
        tokio::fs::write(artifacts.path().join("store-input.json"), snapshot).await?;
    }

    let mut command = Command::new(interpreter);
    command
        .args(["-I", "-u", "-c", WORKER])
        .arg(artifacts.path())
        .arg(socket.unwrap_or(Path::new("")))
        .arg(MAX_SOURCE_BYTES.to_string())
        .arg(IMAGE_STAGING_LIMIT.to_string())
        .arg(STORE_VALUE_LIMIT.to_string())
        .arg(STORE_TOTAL_LIMIT.to_string())
        .current_dir(cwd)
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_ACCESS_TOKEN")
        .env("BARE_HOME", root)
        .env_remove(bare_proto::TOKEN_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // A new session detaches the worker from the TUI's terminal and makes it a group leader.
    // SAFETY: setsid is async-signal-safe, and converting Errno does not allocate.
    unsafe {
        command.pre_exec(|| setsid().map(|_| ()).map_err(io::Error::from));
    }

    let mut child = command
        .spawn()
        .context("Could not start Bare's Python in the session directory")?;

    let group = Pid::from_raw(
        child
            .id()
            .context("Python process has no PID")?
            .cast_signed(),
    );
    let mut stdin = child.stdin.take().context("Python has no stdin pipe")?;
    let stdout = tokio::spawn(collect(
        child.stdout.take().context("Python has no stdout pipe")?,
    ));
    let stderr = tokio::spawn(collect(
        child.stderr.take().context("Python has no stderr pipe")?,
    ));
    let input = tokio::spawn(async move { stdin.write_all(code.as_bytes()).await });

    let (status, interrupted) = tokio::select! {
        biased;
        () = cancel.cancelled() => (None, Some("Interrupted")),
        status = child.wait() => (Some(status), None),
        () = sleep(DEADLINE) => (None, Some("Timed out after 120 seconds")),
    };
    // Kill remaining descendants too, including commands left running by an exited Python process.
    let _ = killpg(group, Signal::SIGKILL);
    let status = match status {
        Some(status) => status?,
        None => child.wait().await?,
    };
    input.abort();

    let (stdout, stderr) = tokio::join!(finish_capture(stdout), finish_capture(stderr));
    let mut detail = stdout;
    if !stderr.is_empty() {
        append_line(&mut detail, &format!("[stderr]\n{stderr}"));
    }
    if let Some(reason) = interrupted {
        append_line(
            &mut detail,
            &format!("{reason}. The call may have left changes in the working directory."),
        );
    } else if !status.success() {
        append_line(&mut detail, &format!("Python exited with {status}."));
    }

    let python_store = if interrupted.is_none() && status.success() {
        read_store(artifacts.path()).await?
    } else {
        None
    };

    let (commands, images, actions) = collect_artifacts(artifacts, transcript, &mut detail).await?;
    let summary = match (interrupted, status.success(), commands) {
        (Some("Interrupted"), _, _) => "Interrupted Python".to_owned(),
        (Some(_), _, _) => "Python timed out".to_owned(),
        (None, false, _) => "Python failed".to_owned(),
        (None, true, 0) => "Ran Python".to_owned(),
        (None, true, 1) => "Ran 1 shell command".to_owned(),
        (None, true, count) => format!("Ran {count} shell commands"),
    };
    Ok(ToolResult {
        summary,
        actions,
        detail,
        images,
        shell_count: (interrupted.is_none() && status.success()).then_some(commands),
        mcp_calls: BTreeMap::new(),
        python_store,
    })
}

async fn collect_artifacts(
    artifacts: tempfile::TempDir,
    transcript: PathBuf,
    detail: &mut String,
) -> Result<(u64, Vec<String>, Vec<crate::activity::Action>)> {
    let commands = tokio::fs::metadata(artifacts.path().join("commands"))
        .await
        .map_or(0, |file| file.len());
    let (images, image_errors, actions) = tokio::task::spawn_blocking(move || {
        let (images, errors) = load_images(artifacts.path());
        let session_dir = transcript
            .parent()
            .expect("transcript is inside session directory");
        let actions = crate::activity::collect(artifacts.path(), session_dir);
        (images, errors, actions)
    })
    .await?;
    for error in image_errors {
        append_line(detail, &format!("[{error}]"));
    }
    if !images.is_empty() {
        append_line(detail, &format!("Attached {} image(s).", images.len()));
    }

    Ok((commands, images, actions))
}
#[expect(
    clippy::zero_sized_map_values,
    reason = "Deserialize only object keys; Python numbers need not fit Rust integers"
)]
async fn read_store(dir: &Path) -> Result<Option<String>> {
    let path = dir.join("store-output.json");
    let metadata = match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        metadata.is_file(),
        "Python store output must be a regular file"
    );

    let mut snapshot = String::new();
    tokio::fs::File::open(path)
        .await?
        .take(STORE_SNAPSHOT_LIMIT as u64 + 1)
        .read_to_string(&mut snapshot)
        .await?;
    ensure!(
        snapshot.len() <= STORE_SNAPSHOT_LIMIT,
        "Python store snapshot exceeded its size limit"
    );

    // Validate the JSON object without converting or narrowing Python's integers.
    serde_json::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(&snapshot)
        .context("Invalid Python store output")?;
    Ok(Some(snapshot))
}

async fn collect(mut reader: impl AsyncRead + Unpin) -> String {
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    let mut clipped = false;
    let mut failed = false;

    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                let keep = read.min(OUTPUT_LIMIT - output.len());
                output.extend_from_slice(&buffer[..keep]);
                clipped |= keep < read;
            }
            Err(_) => {
                failed = true;
                break;
            }
        }
    }

    let mut output = String::from_utf8_lossy(&output).into_owned();
    if clipped {
        append_line(&mut output, "[Output clipped after 24 KiB]");
    }
    if failed {
        append_line(&mut output, "[Could not read remaining output]");
    }
    output
}

async fn finish_capture(mut task: JoinHandle<String>) -> String {
    if let Ok(output) = timeout(Duration::from_secs(1), &mut task).await {
        output.unwrap_or_else(|_| "[Could not collect output]".to_owned())
    } else {
        task.abort();
        "[An output pipe remained open after Python stopped]".to_owned()
    }
}

fn load_images(dir: &Path) -> (Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut errors = Vec::new();
    let mut remaining = ENCODED_IMAGE_LIMIT;

    for index in 0.. {
        let path = dir.join(format!("image-{index}"));
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            break;
        };
        if !metadata.is_file() {
            errors.push("Ignored an invalid image file".into());
            continue;
        }

        match read_file(&path).and_then(|bytes| data_url(&bytes)) {
            Ok(url) if url.len() <= remaining => {
                remaining -= url.len();
                images.push(url);
            }
            Ok(_) => {
                errors.push(format!(
                    "Omitted tool image {} and any remaining images: encoded images would exceed {} MiB for this run",
                    index + 1,
                    ENCODED_IMAGE_LIMIT / (1024 * 1024)
                ));
                break;
            }
            Err(error) => errors.push(error.to_string()),
        }
    }
    (images, errors)
}

fn append_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}
