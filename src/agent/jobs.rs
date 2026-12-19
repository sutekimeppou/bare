use super::{Agent, take_work_time};
use crate::app::{BackgroundTask, Event, Steering};
use crate::chat::Entry;
use crate::runtime::{Capture, Execution, ToolResult};
use crate::session::WorkingCopy;
use crate::{
    bridge::{Bridge, Wait},
    decisions::{DecisionCalls, Decisions},
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::fmt::Write as _;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Instant,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

const MAX_RUNNING: usize = 8;
const MAX_COMPLETED: usize = 16;

#[derive(Deserialize)]
struct Python {
    code: String,
    #[serde(default)]
    background: bool,
}

struct Running {
    waiter: Option<oneshot::Sender<ToolResult>>,
    code: String,
    task: AbortOnDropHandle<()>,
    cancel: CancellationToken,
    capture: Arc<Capture>,
    transcript: WorkingCopy,
    background: bool,
}

pub(super) struct Jobs {
    next_id: u64,
    running: BTreeMap<u64, Running>,
    waits: mpsc::UnboundedSender<Wait>,
    requests: mpsc::UnboundedReceiver<Wait>,
    send: mpsc::UnboundedSender<Completion>,
    results: mpsc::UnboundedReceiver<Completion>,
    notices: Vec<u64>,
    completed: VecDeque<(u64, ToolResult)>,
}

type Completion = (u64, ToolResult);
impl Default for Jobs {
    fn default() -> Self {
        let (waits, requests) = mpsc::unbounded_channel();
        let (send, results) = mpsc::unbounded_channel();
        Self {
            next_id: 0,
            waits,
            requests,
            running: BTreeMap::new(),
            send,
            results,
            notices: Vec::new(),
            completed: VecDeque::new(),
        }
    }
}

impl Jobs {
    pub(super) fn active(&self) -> bool {
        !self.running.is_empty()
    }

    pub(super) fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }

    pub(super) async fn next(&mut self) -> Completion {
        loop {
            tokio::select! {
                biased;
                Some(request) = self.requests.recv() => self.wait(request),
                Some(done) = self.results.recv() => return done,
            }
        }
    }

    fn wait(&mut self, request: Wait) {
        let Wait {
            id,
            terminate,
            reply,
        } = request;
        if reply.is_closed() {
            return;
        }
        if let Some(job) = self.running.get_mut(&id) {
            if terminate {
                job.cancel.cancel();
            }
            if job.waiter.as_ref().is_none_or(oneshot::Sender::is_closed) {
                job.waiter = Some(reply);
            }
        } else if let Some(index) = self.completed.iter().position(|(key, _)| *key == id) {
            let (_, result) = self.completed.remove(index).expect("located result");
            if let Err(result) = reply.send(result) {
                self.completed.insert(index, (id, result));
            } else {
                self.notices.retain(|&key| key != id);
            }
        }
    }
}

impl Agent {
    fn launch(&mut self, Python { code, background }: Python) -> Result<u64> {
        // A foreground Python call must still be able to wait at the background limit.
        ensure!(
            self.jobs.running.len() < MAX_RUNNING + usize::from(!background),
            "Already running {MAX_RUNNING} executions; wait for one first."
        );
        let transcript = self.chat.context.working_copy()?;
        let capture = Arc::new(Capture::default());
        let cancel = CancellationToken::new();
        let execution = Execution {
            code: code.clone(),
            capture: capture.clone(),
            python_store: self.chat.session.store().map(str::to_owned),
            prelude: self.chat.session.prelude().to_owned(),
            output_dir: self.chat.output_dir.path().to_owned(),
            cwd: self.chat.session.info.cwd.clone(),
            root: self.root.clone(),
            transcript: transcript.path(),
            cancel: cancel.clone(),
        };
        let mcp = self.mcp.clone();
        let decisions = self.decisions.clone();
        let id = self.jobs.next_id + 1;
        let bridge = (self.jobs.active()
            || !self.jobs.completed.is_empty()
            || !self.mcp_prompt.is_empty()
            || decisions.is_some())
        .then(|| Bridge::bind(id, self.jobs.waits.clone()))
        .transpose()?;
        let worker = async move {
            let run = execution.run(bridge.as_ref().map(Bridge::path), decisions.as_deref());
            let Some(bridge) = bridge.as_ref() else {
                return run.await;
            };
            let calls = decisions.as_deref().map(Decisions::calls);
            let mut servers = BTreeMap::new();
            let mut result = tokio::select! {
                result = run => result?,
                result = bridge.serve(&mcp, calls.as_ref(), &mut servers) => {
                    result?;
                    anyhow::bail!("Python bridge stopped")
                }
            };
            let count = calls.map_or(0, DecisionCalls::completed);
            if count > 0 {
                result.actions.push(crate::chat::Action::Classify(count));
            }
            result.mcp_calls = servers;
            result.append_images(bridge.take_images());
            Ok(result)
        };
        self.jobs.next_id = id;
        let send = self.jobs.send.clone();
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            use futures_util::FutureExt as _;
            let result = std::panic::AssertUnwindSafe(worker)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Python worker panicked")))
                .unwrap_or_else(|err| ToolResult::failure("Python failed", format!("{err:#}")));
            let _ = send.send((id, result));
        }));
        self.jobs.running.insert(
            id,
            Running {
                code,
                task,
                cancel,
                capture,
                transcript,
                background: false,
                waiter: None,
            },
        );
        Ok(id)
    }

    pub(super) async fn stop_jobs(&mut self) {
        for job in self.jobs.running.values() {
            job.cancel.cancel();
        }
        while self.jobs.active() {
            let done = self.jobs.next().await;
            self.complete_idle(done);
        }
        self.jobs.completed.clear();
        self.jobs.notices.clear();
    }

    pub(super) fn complete_idle(&mut self, done: Completion) {
        let before = self.jobs.notices.len();
        if let Err(error) = self.complete(done, None).and_then(|_| self.collect_jobs()) {
            self.emit(Event::MetricsError(format!(
                "Could not save Python result: {error:#}"
            )));
        }
        if self.jobs.notices.len() > before {
            self.emit(Event::Wake);
        }
    }

    pub(super) fn collect_jobs(&mut self) -> Result<()> {
        while let Ok(request) = self.jobs.requests.try_recv() {
            self.jobs.wait(request);
        }
        while let Ok(done) = self.jobs.results.try_recv() {
            self.complete(done, None)?;
        }
        Ok(())
    }

    fn complete(
        &mut self,
        done: Completion,
        observing: Option<(u64, &mut Instant)>,
    ) -> Result<Option<ToolResult>> {
        let (id, mut result) = done;
        let job = self.jobs.running.remove(&id).expect("running");
        if !job.background && result.shell_count.is_some() {
            match job.transcript.publish(&mut self.chat.context) {
                Ok(Some(edit)) => self.context_edit(edit)?,
                Ok(None) => {}
                Err(error) => write!(result.detail, "\nTranscript edit rejected: {error:#}")?,
            }
        }
        let observed = observing.filter(|(target, _)| *target == id);
        let elapsed = observed.map(|(_, since)| take_work_time(since, Instant::now()));
        // Commit Python state on completion, not when the model eventually calls wait.
        let mut result = self.activity(Some(job.code), result, elapsed.unwrap_or_default())?;
        if job.background {
            result.summary = format!("Execution #{id} finished: {}", result.summary);
        }
        if elapsed.is_some() {
            return Ok(Some(result));
        }
        if let Some(waiter) = job.waiter {
            match waiter.send(result) {
                Ok(()) => return Ok(None),
                Err(unclaimed) => result = unclaimed,
            }
        }
        if self.jobs.completed.len() == MAX_COMPLETED {
            self.jobs.completed.pop_front();
        }
        if !job.cancel.is_cancelled() {
            self.jobs.notices.push(id);
        }
        self.jobs.completed.push_back((id, result));
        Ok(None)
    }

    // Only add completion notices between model steps, never between a call and its output.
    // Leave the instructions stable so running tasks don't invalidate the prompt cache.
    pub(super) fn notify_completed(&mut self) -> Result<()> {
        let mut summaries = Vec::new();
        for id in self.jobs.notices.drain(..) {
            if let Some((_, result)) = self.jobs.completed.iter().find(|(key, _)| *key == id) {
                summaries.push(result.summary.as_str());
            }
        }
        if !summaries.is_empty() {
            let content = format!(
                "{}\nUse `print(wait(id))` in Python to collect remaining output.",
                summaries.join("\n")
            );
            self.chat.context.append(vec![
                serde_json::json!({"role":"developer","content":content}),
            ])?;
        }
        Ok(())
    }

    fn activity(
        &mut self,
        code: Option<String>,
        mut result: ToolResult,
        work_ms: u64,
    ) -> Result<ToolResult> {
        let store = if let Some(delta) = result.python_store.take() {
            match crate::runtime::merge_store(self.chat.session.store(), &delta) {
                Ok(store) => Some(store),
                Err(error) => {
                    write!(result.detail, "\nStore changes rejected: {error:#}")?;
                    None
                }
            }
        } else {
            None
        };
        let prelude = match result.prelude.take() {
            Some(edit) if edit.original == self.chat.session.prelude() => Some(edit.updated),
            Some(_) => {
                result
                    .detail
                    .push_str("\nPrelude edit rejected: prelude changed while Python was running.");
                None
            }
            None => None,
        };
        let snapshot = self.chat.session.save_snapshot(store, prelude)?;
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
        Ok(result)
    }

    pub(super) async fn run_tool(
        &mut self,
        call: &Value,
        cancel: &CancellationToken,
        steering: &Steering,
        since: &mut Instant,
    ) -> Result<ToolResult> {
        if cancel.is_cancelled() || !steering.pending().is_empty() {
            let skipped = ToolResult::failure("Skipped tool", "Interrupted before execution.");
            return self.activity(None, skipped, take_work_time(since, Instant::now()));
        }
        if call["name"] != "python" {
            return self.tool_error("Use python".into(), since);
        }
        let args = call["arguments"].as_str().unwrap_or_default();
        let python: Python = match serde_json::from_str(args) {
            Ok(python) => python,
            Err(error) => return self.tool_error(error.to_string(), since),
        };
        let background = python.background;
        let id = match self.launch(python) {
            Ok(id) => id,
            Err(error) => return self.tool_error(format!("{error:#}"), since),
        };
        if background {
            return self.detach(id, String::new(), since);
        }
        self.emit(Event::Status(Some("Running")));
        let mut terminate = false;
        loop {
            tokio::select! {
                biased;
                done = self.jobs.next() => {
                    if let Some(result) = self.complete(done, Some((id, since)))? {
                        return Ok(result);
                    }
                }
                () = cancel.cancelled(), if !terminate => {
                    self.jobs.running[&id].cancel.cancel();
                    terminate = true;
                }
                () = steering.ready(), if !terminate => break,
            }
        }
        let detail = self.jobs.running[&id].capture.take(false);
        self.detach(id, detail, since)
    }

    fn detach(&mut self, id: u64, detail: String, since: &mut Instant) -> Result<ToolResult> {
        let job = self.jobs.running.get_mut(&id).expect("running");
        if !job.background {
            job.background = true;
            let _ = self.events.send(Event::Background(BackgroundTask {
                task: job.task.abort_handle(),
                capture: job.capture.clone(),
                id,
                code: job.code.clone(),
                cancel: job.cancel.clone(),
            }));
        }
        let result = ToolResult {
            summary: format!("Execution running with ID {id}"),
            detail,
            ..ToolResult::default()
        };
        let code = job.code.clone();
        self.activity(Some(code), result, take_work_time(since, Instant::now()))
    }

    fn tool_error(&mut self, error: String, since: &mut Instant) -> Result<ToolResult> {
        let result = ToolResult::failure("Tool failed", error);
        self.activity(None, result, take_work_time(since, Instant::now()))
    }
}
