use super::Agent;
use crate::session::WorkingCopy;
use crate::{bridge::Bridge, decisions::Decisions};
use anyhow::{Context, Result, ensure};
use bare_mcp::Mcp;
use bare_proto::{BackgroundTask, Entry, Event, Steering};
use bare_runtime::{Capture, Execution, ToolResult};
use serde::Deserialize;
use serde_json::Value;
use std::fmt::Write as _;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    task::{Id, JoinSet},
};
use tokio_util::sync::CancellationToken;

const MAX_RUNNING: usize = 8;
const MAX_COMPLETED: usize = 16;

#[derive(Deserialize)]
struct Python {
    code: String,
    yield_time_ms: Option<u64>,
}
#[derive(Deserialize)]
struct Wait {
    id: u64,
    yield_time_ms: Option<u64>,
    #[serde(default)]
    terminate: bool,
}

pub(super) enum Observation {
    Activity(Option<String>, ToolResult),
    Recorded(ToolResult),
}

struct Running {
    code: String,
    task: Id,
    cancel: CancellationToken,
    capture: Arc<Capture>,
    transcript: WorkingCopy,
    background: Arc<AtomicBool>,
}

#[derive(Default)]
pub(super) struct Jobs {
    next_id: u64,
    running: BTreeMap<u64, Running>,
    workers: JoinSet<Finished>,
    notices: Vec<u64>,
    completed: VecDeque<(u64, ToolResult)>,
}

pub(super) struct Finished {
    result: ToolResult,
    notified: bool,
}

type Completion = Result<(Id, Finished), tokio::task::JoinError>;

impl Jobs {
    pub(super) fn active(&self) -> bool {
        !self.running.is_empty()
    }

    pub(super) async fn next(&mut self) -> Completion {
        self.workers
            .join_next_with_id()
            .await
            .expect("active worker")
    }
}

struct Worker {
    execution: Execution,
    cwd: PathBuf,
    root: PathBuf,
    transcript: PathBuf,
    cancel: CancellationToken,
    mcp: Arc<Mutex<Mcp>>,
    decisions: Option<Arc<Decisions>>,
    bridge: Option<Bridge>,
}

impl Worker {
    async fn run(self) -> Result<ToolResult> {
        let worker = bare_runtime::run(
            self.execution,
            &self.cwd,
            &self.root,
            self.transcript,
            &self.cancel,
            self.bridge.as_ref().map(Bridge::path),
            self.decisions.as_ref().and_then(|d| d.key_env.as_deref()),
        );
        let Some(bridge) = &self.bridge else {
            return worker.await;
        };
        let decisions = self.decisions.as_deref().map(Decisions::calls);
        let mut calls = BTreeMap::new();
        let mut result = tokio::select! {
            result = worker => result?,
            result = bridge.serve(&self.mcp, decisions.as_ref(), &mut calls) => {
                result?;
                anyhow::bail!("Python bridge stopped")
            }
        };
        if let Some(decisions) = decisions {
            let count = decisions.completed();
            if count > 0 {
                result.actions.push(bare_proto::Action::Classify(count));
            }
        }
        result.mcp_calls = calls;
        Ok(result)
    }
}

impl Agent {
    fn launch(&mut self, code: String) -> Result<u64> {
        ensure!(
            self.jobs.running.len() < MAX_RUNNING,
            "Already running {MAX_RUNNING} executions; wait for one first."
        );
        let transcript = self.chat.context.working_copy()?;
        let capture = Arc::new(Capture::default());
        let cancel = CancellationToken::new();
        let worker = Worker {
            execution: Execution {
                code: code.clone(),
                capture: capture.clone(),
                python_store: self.chat.python_store.clone(),
                classify: self.decisions.is_some(),
            },
            cwd: self.chat.session.info.cwd.clone(),
            root: self.root.clone(),
            transcript: transcript.path(),
            cancel: cancel.clone(),
            mcp: self.mcp.clone(),
            decisions: self.decisions.clone(),
            bridge: (self.has_mcp || self.decisions.is_some())
                .then(Bridge::bind)
                .transpose()?,
        };
        self.jobs.next_id += 1;
        let id = self.jobs.next_id;
        let background = Arc::new(AtomicBool::new(false));
        let visible = background.clone();
        let events = self.events.clone();
        let handle = self.jobs.workers.spawn(async move {
            let result = worker
                .run()
                .await
                .unwrap_or_else(|err| ToolResult::message("Python failed", format!("{err:#}")));
            // Don't wait for the next model response to update /tasks.
            let notified = visible.load(Ordering::Acquire);
            if notified {
                let _ = events.send(Event::TaskFinished(id));
            }
            Finished { result, notified }
        });
        self.jobs.running.insert(
            id,
            Running {
                code,
                task: handle.id(),
                cancel,
                capture,
                transcript,
                background,
            },
        );
        Ok(id)
    }

    pub(super) async fn stop_jobs(&mut self) {
        for job in self.jobs.running.values() {
            job.cancel.cancel();
        }
        while let Some(done) = self.jobs.workers.join_next_with_id().await {
            if let Err(error) = self.complete(done, None) {
                self.emit(Event::MetricsError(format!(
                    "Could not save Python result: {error:#}"
                )));
            }
        }
        self.jobs.completed.clear();
        self.jobs.notices.clear();
    }

    pub(super) fn collect_jobs(&mut self) -> Result<()> {
        while let Some(done) = self.jobs.workers.try_join_next_with_id() {
            self.complete(done, None)?;
        }
        Ok(())
    }

    pub(super) fn complete(
        &mut self,
        done: Completion,
        observing: Option<u64>,
    ) -> Result<Option<Observation>> {
        let (
            task,
            Finished {
                mut result,
                notified,
            },
        ) = done.unwrap_or_else(|err| {
            (
                err.id(),
                Finished {
                    result: ToolResult::message("Python failed", err.to_string()),
                    notified: false,
                },
            )
        });
        let id = *self
            .jobs
            .running
            .iter()
            .find(|(_, j)| j.task == task)
            .expect("registered task")
            .0;
        let job = self.jobs.running.remove(&id).expect("running");
        if result.shell_count.is_some()
            && let Err(error) = job.transcript.publish(&self.chat.context)
        {
            write!(result.detail, "\nTranscript edit rejected: {error:#}")?;
        }
        if let Some(delta) = result.python_store.take() {
            match bare_runtime::merge_store(self.chat.python_store.as_deref(), &delta) {
                Ok(store) => result.python_store = Some(store),
                Err(error) => write!(result.detail, "\nStore changes rejected: {error:#}")?,
            }
        }
        if job.background.load(Ordering::Acquire) {
            if !notified {
                self.emit(Event::TaskFinished(id));
            }
            result.summary = format!("Execution #{id} finished: {}", result.summary);
        }
        if observing == Some(id) {
            return Ok(Some(Observation::Activity(Some(job.code), result)));
        }
        // Commit the store on completion, not when the model eventually calls wait.
        self.activity(Some(job.code), &mut result, 0)?;
        if self.jobs.completed.len() == MAX_COMPLETED {
            self.jobs.completed.pop_front();
        }
        self.jobs.notices.push(id);
        self.jobs.completed.push_back((id, result));
        Ok(None)
    }

    // Only add completion notices between model steps, never between a call and its output.
    // Leave the instructions stable so running tasks don't invalidate the prompt cache.
    pub(super) fn notify_completed(&mut self) -> Result<()> {
        if self.jobs.notices.is_empty() {
            return Ok(());
        }
        let summaries: Vec<_> = self
            .jobs
            .completed
            .iter()
            .filter(|(id, _)| self.jobs.notices.contains(id))
            .map(|(_, result)| result.summary.as_str())
            .collect();
        if !summaries.is_empty() {
            let content = format!(
                "{}\nUse wait to collect remaining output.",
                summaries.join("\n")
            );
            self.chat.context.append(vec![
                serde_json::json!({"role":"developer","content":content}),
            ])?;
        }
        self.jobs.notices.clear();
        Ok(())
    }

    pub(super) fn activity(
        &mut self,
        code: Option<String>,
        result: &mut ToolResult,
        work_ms: u64,
    ) -> Result<()> {
        let snapshot = result
            .python_store
            .as_deref()
            .map(|s| self.chat.session.save_store(s))
            .transpose()?;
        self.record(Entry::Activity {
            snapshot,
            shell_count: result.shell_count.take(),
            summary: result.summary.clone(),
            actions: std::mem::take(&mut result.actions),
            detail: result.detail.clone(),
            work_ms,
            code,
            mcp_calls: std::mem::take(&mut result.mcp_calls),
        })?;
        if let Some(store) = result.python_store.take() {
            self.chat.python_store = Some(store);
        }
        Ok(())
    }

    pub(super) async fn execute(
        &mut self,
        call: &Value,
        cancel: &CancellationToken,
        steering: &Steering,
    ) -> Result<Observation> {
        if cancel.is_cancelled() || !steering.pending().is_empty() {
            return Ok(Observation::Activity(
                None,
                ToolResult::message("Skipped tool", "Interrupted before execution."),
            ));
        }
        let args = call["arguments"].as_str().unwrap_or_default();
        let (id, ms, mut terminate) = match call["name"].as_str() {
            Some("python") => {
                let args: Python = serde_json::from_str(args)?;
                (
                    self.launch(args.code)?,
                    args.yield_time_ms.unwrap_or(30_000),
                    false,
                )
            }
            Some("wait") => {
                let args: Wait = serde_json::from_str(args)?;
                if let Some(index) = self
                    .jobs
                    .completed
                    .iter()
                    .position(|(id, _)| *id == args.id)
                {
                    let (_, result) = self.jobs.completed.remove(index).expect("located result");
                    return Ok(Observation::Recorded(result));
                }
                (
                    args.id,
                    args.yield_time_ms.unwrap_or(10_000),
                    args.terminate,
                )
            }
            _ => anyhow::bail!("Use python or wait"),
        };
        self.emit(Event::Status(Some("Running")));
        let job = self
            .jobs
            .running
            .get(&id)
            .with_context(|| format!("Unknown or already collected execution #{id}"))?;
        let foreground = !job.background.load(Ordering::Acquire);
        let capture = job.capture.clone();
        if terminate {
            job.cancel.cancel();
        }
        let timeout = tokio::time::sleep(Duration::from_millis(ms));
        tokio::pin!(timeout);
        loop {
            if ms == 0 && !terminate && foreground {
                break;
            }
            tokio::select! {
                biased;
                done = self.jobs.next() => {
                    if let Some(result) = self.complete(done, Some(id))? {
                        return Ok(result);
                    }
                }
                () = cancel.cancelled(), if !terminate => {
                    // Esc stops a foreground command, but only detaches a wait.
                    if !foreground { break; }
                    self.jobs.running[&id].cancel.cancel();
                    terminate = true;
                }
                () = steering.ready(), if !terminate => break,
                () = capture.yielded.notified(), if !terminate => break,
                () = &mut timeout, if !terminate => break,
            }
        }
        let job = &self.jobs.running[&id];
        if foreground {
            let cancel = job.cancel.clone();
            let output = capture.clone();
            self.emit(Event::Background(BackgroundTask {
                preview: Box::new(move || output.preview()),
                id,
                code: job.code.clone(),
                cancel,
            }));
            job.background.store(true, Ordering::Release);
        }
        Ok(Observation::Activity(
            Some(job.code.clone()),
            ToolResult::message(
                format!("Execution running with ID {id}"),
                capture.take(false),
            ),
        ))
    }
}
