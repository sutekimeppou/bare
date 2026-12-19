mod activity;
mod capture;
pub use capture::Capture;
pub mod attachments;
mod python;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::{fs, io};

use crate::process::{ProcessGroup, detach, remove_secrets};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::runtime::attachments::{MAX_SOURCE_BYTES, data_url, read_file};

pub use self::python::{Cli as PythonCli, cli as python_cli};

const WORKER: &str = include_str!("worker.py");
const PRELUDE_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 24 * 1024;
const IMAGE_STAGING_LIMIT: usize = 72 * 1024 * 1024;
const ENCODED_IMAGE_LIMIT: usize = 16 * 1024 * 1024;
pub const STORE_VALUE_LIMIT: usize = 256 * 1024;
pub const STORE_TOTAL_LIMIT: usize = 1024 * 1024;
// Allow JSON escaping and object syntax in the delta.
const STORE_SNAPSHOT_LIMIT: usize = STORE_TOTAL_LIMIT * 6 + 2;

pub struct PreludeEdit {
    pub original: String,
    pub updated: String,
}

#[derive(Default)]
pub struct ToolResult {
    pub summary: String,
    pub shell_count: Option<u64>,
    pub actions: Vec<crate::chat::Action>,
    pub detail: String,
    pub images: Vec<String>,
    pub mcp_calls: BTreeMap<String, usize>,
    pub python_store: Option<String>,
    pub prelude: Option<PreludeEdit>,
}

impl ToolResult {
    pub fn failure(summary: &str, detail: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            detail: detail.into(),
            actions: vec![crate::chat::Action::Failure],
            ..Self::default()
        }
    }

    pub fn append_images(&mut self, images: Vec<String>) {
        let mut remaining =
            ENCODED_IMAGE_LIMIT - self.images.iter().map(String::len).sum::<usize>();
        for image in images {
            if image.len() > remaining {
                append_line(
                    &mut self.detail,
                    "Omitted remaining background images: encoded images would exceed 16 MiB for this run.",
                );
                break;
            }
            remaining -= image.len();
            self.images.push(image);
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

pub struct Execution {
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub transcript: PathBuf,
    pub cancel: CancellationToken,
    pub code: String,
    pub capture: Arc<Capture>,
    pub output_dir: PathBuf,
    pub prelude: String,
    pub python_store: Option<String>,
}

impl Execution {
    pub async fn run(
        self,
        socket: Option<&Path>,
        decisions: Option<&crate::decisions::Decisions>,
    ) -> Result<ToolResult> {
        let decision_key_env = decisions.and_then(|d| d.config.api_key_env.as_deref());
        let interpreter = tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                return Ok(ToolResult::failure("Skipped Python", "Interrupted before execution."));
            }
            result = python::interpreter(&self.root, decision_key_env) => result?,
        };

        let artifacts = tempfile::tempdir()?;
        let prelude_path = artifacts.path().join("prelude.py");
        tokio::fs::write(&prelude_path, &self.prelude).await?;
        if let Some(snapshot) = self.python_store {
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
            .arg(&self.transcript)
            .arg(&self.output_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        detach(&mut command);
        remove_secrets(&mut command, decision_key_env);
        if decisions.is_some() {
            command.arg("classify");
        }
        command.current_dir(self.cwd).env("BARE_HOME", self.root);
        let mut child = command
            .spawn()
            .context("Could not start Bare's Python in the session directory")?;

        let group = ProcessGroup(child.id().context("Python process has no PID")?);
        let mut stdin = child.stdin.take().context("Python has no stdin pipe")?;
        let stdout = tokio::spawn(self.capture.clone().collect(
            child.stdout.take().context("Python has no stdout pipe")?,
            true,
        ));
        let stderr = tokio::spawn(self.capture.clone().collect(
            child.stderr.take().context("Python has no stderr pipe")?,
            false,
        ));
        let input = tokio::spawn(async move { stdin.write_all(self.code.as_bytes()).await });

        let (status, interrupted) = tokio::select! {
            biased;
            () = self.cancel.cancelled() => (None, Some("Interrupted")),
            status = child.wait() => (Some(status), None),
        };
        // Kill remaining descendants too, including commands left running by an exited Python process.
        drop(group);
        let status = match status {
            Some(status) => status?,
            None => child.wait().await?,
        };
        input.abort();

        tokio::join!(capture::finish(stdout), capture::finish(stderr));
        let mut detail = self.capture.take(true);
        if let Some(reason) = interrupted {
            append_line(
                &mut detail,
                &format!("{reason}. The call may have left changes in the working directory."),
            );
        } else if !status.success() {
            append_line(&mut detail, &format!("Python exited with {status}."));
        }

        let (python_store, prelude) = if interrupted.is_none() {
            let edit = match read_snapshot(&prelude_path, PRELUDE_LIMIT)
                .await
                .context("Expected a regular UTF-8 file up to 64 KiB")
                .and_then(|text| {
                    text.context("Missing Python prelude; write an empty string to clear it")
                }) {
                Ok(updated) if updated != self.prelude => Some(PreludeEdit {
                    original: self.prelude,
                    updated,
                }),
                Ok(_) => None,
                Err(error) => {
                    write!(detail, "\nPrelude edit rejected: {error:#}")?;
                    None
                }
            };
            let store = read_snapshot(
                &artifacts.path().join("store-output.json"),
                STORE_SNAPSHOT_LIMIT,
            )
            .await
            .context("Invalid Python store output")?;
            (store, edit)
        } else {
            (None, None)
        };

        let (commands, images, mut actions) =
            collect_artifacts(artifacts, self.transcript, &mut detail).await?;
        let summary = match (interrupted, status.success(), commands) {
            (Some(_), _, _) => "Interrupted Python".to_owned(),
            (None, false, _) => "Python failed".to_owned(),
            (None, true, 0) => "Ran Python".to_owned(),
            (None, true, 1) => "Ran 1 shell command".to_owned(),
            (None, true, count) => format!("Ran {count} shell commands"),
        };
        if actions.is_empty() && (interrupted.is_some() || !status.success()) {
            actions.push(crate::chat::Action::Failure);
        }
        Ok(ToolResult {
            summary,
            actions,
            detail,
            images,
            shell_count: (interrupted.is_none() && status.success()).then_some(commands),
            mcp_calls: BTreeMap::new(),
            python_store,
            prelude,
        })
    }
}

async fn collect_artifacts(
    artifacts: tempfile::TempDir,
    transcript: PathBuf,
    detail: &mut String,
) -> Result<(u64, Vec<String>, Vec<crate::chat::Action>)> {
    let commands = tokio::fs::metadata(artifacts.path().join("commands"))
        .await
        .map_or(0, |file| file.len());
    let (images, image_errors, actions) = tokio::task::spawn_blocking(move || {
        let (images, errors) = load_images(artifacts.path());
        let session_dir = transcript
            .parent()
            .expect("transcript is inside session directory");
        let actions = activity::collect(artifacts.path(), session_dir);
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

async fn read_snapshot(path: &Path, limit: usize) -> Result<Option<String>> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_file(), "Expected a regular file");
    let mut snapshot = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(limit as u64 + 1)
        .read_to_end(&mut snapshot)
        .await?;
    ensure!(snapshot.len() <= limit, "Snapshot exceeded its size limit");
    Ok(Some(String::from_utf8(snapshot)?))
}

pub fn merge_store(current: Option<&str>, changes: &str) -> Result<String> {
    // Borrow the worker's encoding: Python integers may exceed u64.
    type Entries<'a> = BTreeMap<String, &'a serde_json::value::RawValue>;
    let mut store: Entries = serde_json::from_str(current.unwrap_or("{}"))?;
    for (key, value) in serde_json::from_str::<Entries>(changes)? {
        if value.get() == "null" {
            store.remove(&key);
        } else {
            ensure!(
                value.get().len() <= STORE_VALUE_LIMIT,
                "Python store value exceeded its size limit"
            );
            store.insert(key, value);
        }
    }
    let cost = store
        .iter()
        .map(|(key, value)| key.len() + value.get().len())
        .sum::<usize>();
    ensure!(
        cost <= STORE_TOTAL_LIMIT,
        "Concurrent writes exceeded Python store capacity"
    );
    Ok(serde_json::to_string(&store)?)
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
