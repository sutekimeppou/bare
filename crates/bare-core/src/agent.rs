use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config;
use crate::decisions::Decisions;
use crate::openai::{InterruptedStream, OpenAi, RejectedTranscript, Response, ResponseDelta};
use crate::resources::Resources;
use crate::session::{ContextEdit, ModelContext, Session};
use bare_mcp::{self as mcp, AuthAction, Mcp};
use bare_proto::{
    Config, Entry, Event, ModelSettings, OpenedChat, Outcome, Prompt, SessionUsage, SkillInfo,
    Steering, TranscriptEdit,
};
use bare_runtime::{ToolResult, attachments};
type Login = (String, tokio_util::task::AbortOnDropHandle<Result<bool>>);
type Command = bare_proto::Command<CancellationToken>;
const STREAM_RETRIES: [(u64, &str); 3] = [
    (2, "Retrying (1/3)"),
    (4, "Retrying (2/3)"),
    (8, "Retrying (3/3)"),
];

mod jobs;

// Everything that changes together when opening or switching chats.
struct Chat {
    session: Session,
    context: ModelContext,
    resources: Resources,
    settings: ModelSettings,
    system_prompt: String,
    mcp_prompt: String,
    usage: SessionUsage,
    python_store: Option<String>,
}

impl Chat {
    fn open(
        root: &std::path::Path,
        config: &Config,
        mut session: Session,
    ) -> Result<(Self, OpenedChat)> {
        let info = session.info.clone();
        ensure!(
            info.cwd.is_dir(),
            "Session directory no longer exists: {}",
            info.cwd.display()
        );
        let (history, usage) = session.replay()?;
        let context = session.context()?;
        session.release();

        let settings = config::settings(&info, config);
        let system_prompt = config::read_system_prompt(&settings, root)?;
        let resources = Resources::load(root, &info.cwd);
        let python_store = session.store(history.len())?;
        let view = OpenedChat {
            persisted: session.persisted(),
            info,
            history,
            usage: usage.clone(),
            effort: settings.reasoning_effort.clone(),
            skills: resources
                .skills()
                .map(|s| SkillInfo {
                    name: s.name.clone(),
                    description: s.description.clone(),
                })
                .collect(),
        };
        Ok((
            Self {
                session,
                context,
                resources,
                settings,
                system_prompt,
                mcp_prompt: String::new(),
                usage,
                python_store,
            },
            view,
        ))
    }
}

pub struct Agent {
    openai: Arc<OpenAi>,
    root: PathBuf,
    config: Config,
    chat: Chat,
    mcp: Arc<Mutex<Mcp>>,
    has_mcp: bool,
    decisions: Option<Arc<Decisions>>,
    jobs: jobs::Jobs,
    events: UnboundedSender<Event>,
}

impl Agent {
    pub fn new(
        openai: Arc<OpenAi>,
        root: PathBuf,
        session: Session,
        mut config: Config,
        events: UnboundedSender<Event>,
    ) -> Result<(Self, OpenedChat)> {
        let (chat, view) = Chat::open(&root, &config, session)?;
        let decisions = config
            .decision_models
            .openai
            .take()
            .map(Decisions::new)
            .transpose()?
            .map(Arc::new);
        let mcp = Mcp::new(
            root.clone(),
            view.info.cwd.clone(),
            std::mem::take(&mut config.mcp_servers),
            decisions.as_ref().and_then(|d| d.key_env.as_deref()),
        )?;
        Ok((
            Self {
                openai,
                root,
                config,
                chat,
                decisions,
                has_mcp: mcp.configured(),
                mcp: Arc::new(Mutex::new(mcp)),
                jobs: jobs::Jobs::default(),
                events,
            },
            view,
        ))
    }

    pub async fn run(mut self, mut commands: UnboundedReceiver<Command>) {
        // Keep disk and clipboard work responsive even while a model turn owns the agent.
        let (send, mut inbox) = tokio::sync::mpsc::unbounded_channel();
        let root = self.root.clone();
        let events = self.events.clone();
        let forward = async move {
            while let Some(command) = commands.recv().await {
                let root = root.clone();
                let events = events.clone();
                match command {
                    Command::ListChats => {
                        tokio::task::spawn_blocking(move || {
                            let _ = events.send(Event::Chats(
                                Session::saved_chats(&root).map_err(|e| e.to_string()),
                            ));
                        });
                    }
                    Command::LoadRecallImages {
                        request,
                        session: id,
                        images,
                    } => {
                        tokio::task::spawn_blocking(move || {
                            let result =
                                Session::open(&root, id, None).and_then(|s| s.images(&images));
                            let _ = events.send(Event::RecallImages(
                                request,
                                result.map_err(|e| e.to_string()),
                            ));
                        });
                    }
                    Command::AttachImage(request, source) => {
                        tokio::task::spawn_blocking(move || {
                            let _ = events.send(Event::Attached(
                                request,
                                attachments::attach(source).map_err(|e| e.to_string()),
                            ));
                        });
                    }
                    other => {
                        if send.send(other).is_err() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::join!(forward, self.dispatch(&mut inbox));
    }

    async fn mcp_auth(&mut self, name: &str, action: AuthAction, login: &mut Option<Login>) {
        let events = self.events.clone();
        let mut mcp = self.mcp.lock().await;
        let message = match action {
            AuthAction::Cancel => {
                if let Some((_, task)) = login.take() {
                    task.abort();
                    let _ = task.await;
                }
                "Sign-in cancelled".into()
            }
            _ if login.is_some() => "Another sign-in is in progress".into(),
            AuthAction::Login => match mcp.login(name, move |url| {
                events
                    .send(Event::McpAuthUrl(url.to_owned()))
                    .map_err(|_| anyhow::anyhow!("The interface closed"))
            }) {
                Ok(flow) => {
                    let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(flow));
                    *login = Some((name.to_owned(), task));
                    format!("Preparing sign-in for {name}")
                }
                Err(error) => format!("{name} sign-in failed: {error}"),
            },
            AuthAction::Logout => match mcp.logout(name).await {
                Ok(()) => {
                    mcp.manage(name, mcp::Action::Reconnect).await;
                    mcp.load_views(&self.events);
                    format!("Signed out of {name}")
                }
                Err(error) => format!("{name} sign-out failed: {error}"),
            },
        };
        self.emit(Event::McpAuth(
            login.as_ref().map(|(name, _)| name.clone()),
            message,
        ));
    }

    async fn call_model(
        &mut self,
        cancel: &CancellationToken,
        prompt_id: Uuid,
        steering: &Steering,
    ) -> (Option<Result<Response>>, bool) {
        self.emit(Event::Status(Some("Waiting")));
        let timestamp = timestamp_ms();
        let started = Instant::now();
        let mut first_token = None;
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            () = steering.ready() => None,
            result = self.request(&mut first_token) => Some(result),
        };
        let (status, response) = match &result {
            Some(Ok(response)) => ("completed", Some(response)),
            Some(Err(_)) => ("failed", None),
            None if !cancel.is_cancelled() => ("steered", None),
            None => ("cancelled", None),
        };
        let recorded = self.metric(&json!({
            "type": "model_call",
            "timestamp_ms": timestamp,
            "duration_ms": started.elapsed().as_millis(),
            "ttft_ms": first_token.map(|t| t.duration_since(started).as_millis()),
            "prompt_id": prompt_id,
            "model": self.chat.session.info.model,
            "reasoning_effort": self.chat.settings.reasoning_effort,
            "tier": response.and_then(|r| r.tier.as_ref()),
            "status": status,
            "usage": response.and_then(|r| r.usage.as_ref()),
        }));
        (result, recorded)
    }

    async fn dispatch(&mut self, commands: &mut UnboundedReceiver<Command>) {
        let mut login: Option<Login> = None;
        let mut deferred = None;
        loop {
            let command = if let Some(command) = deferred.take() {
                command
            } else {
                tokio::select! {
                    done = self.jobs.next(), if self.jobs.active() => {
                        if let Err(err) = self.complete(done, None) {
                            self.emit(Event::MetricsError(format!("Could not save Python result: {err:#}")));
                        }
                        self.release_idle();
                        continue;
                    }
                    command = commands.recv() => match command {
                        Some(command) => command,
                        None => break,
                    },
                    result = async { (&mut login.as_mut().expect("guarded login").1).await }, if login.is_some() => {
                        let (name, _) = login.take().expect("completed login");
                        let message = match result {
                            Ok(Ok(true)) => {
                                self.mcp.lock().await.manage(&name, mcp::Action::Reconnect).await;
                                self.mcp.lock().await.load_views(&self.events);
                                format!("Signed in to {name}")
                            }
                            Ok(Ok(false)) => format!("{name} allows unauthenticated connections"),
                            Ok(Err(error)) => format!("{name} sign-in failed: {error}"),
                            Err(_) => format!("{name} sign-in stopped"),
                        };
                        self.emit(Event::McpAuth(None, message));
                        continue;
                    }
                }
            };
            let result = match command {
                Command::ListChats
                | Command::LoadRecallImages { .. }
                | Command::AttachImage(..) => {
                    unreachable!()
                }
                Command::LoadMcp => {
                    self.mcp.lock().await.load_views(&self.events);
                    continue;
                }
                Command::Send {
                    prompt,
                    cancel,
                    steering,
                } => {
                    self.turn(prompt, &cancel, &steering, commands, &mut deferred)
                        .await
                }
                Command::McpAuth(name, action) => {
                    self.mcp_auth(&name, action, &mut login).await;
                    continue;
                }
                Command::Mcp(name, action) => {
                    let mut mcp = self.mcp.lock().await;
                    mcp.manage(&name, action).await;
                    self.has_mcp = mcp.configured();
                    if matches!(action, mcp::Action::Enable | mcp::Action::Disable) {
                        self.chat.mcp_prompt.clear();
                    }
                    mcp.load_views(&self.events);
                    continue;
                }
                Command::SetModel(model) => {
                    self.change_settings(Some(model), None);
                    self.release_idle();
                    continue;
                }
                Command::SetEffort(effort) => {
                    self.change_settings(None, Some(effort));
                    self.release_idle();
                    continue;
                }
                Command::SwitchChat(id) => {
                    let result = self.switch_chat(id).await;
                    self.emit(Event::ChatResult(Box::new(
                        result.map_err(|e| format!("{e:#}")),
                    )));
                    continue;
                }
                Command::Fork => {
                    self.stop_jobs().await;
                    self.fork().map(|()| Outcome::Done)
                }
                Command::Rewind(prompt_id) => {
                    self.stop_jobs().await;
                    self.rewind(prompt_id).map(|()| Outcome::Done)
                }
            };
            self.finish_command(result);
        }
        self.stop_jobs().await;
        self.mcp.lock().await.close().await;
    }

    fn finish_command(&mut self, result: Result<Outcome>) {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.emit(Event::ClearDraft);
                let entry = Entry::Notice {
                    text: format!("{error:#}"),
                };
                if self.chat.session.is_writing() && self.chat.session.record(&entry).is_err() {
                    self.emit(Event::Status(Some("Could not save the session")));
                }
                self.emit(Event::Entry(entry));
                Outcome::Failed
            }
        };
        self.release_idle();
        self.emit(Event::Finished(outcome));
    }

    fn release_idle(&mut self) {
        if !self.jobs.active() {
            self.chat.session.release();
        }
    }

    fn change_settings(&mut self, model: Option<String>, effort: Option<String>) {
        let changing_model = model.is_some();
        match self.save_settings(model, effort) {
            Ok(()) if !changing_model => self.emit(Event::EffortChanged(
                self.chat.settings.reasoning_effort.clone(),
            )),
            Ok(()) => self.emit(Event::ModelChanged {
                model: self.chat.session.info.model.clone(),
                effort: self.chat.settings.reasoning_effort.clone(),
            }),
            Err(error) => self.emit(Event::SettingsError {
                model: changing_model,
                message: format!("{error:#}"),
            }),
        }
    }

    fn save_settings(&mut self, model: Option<String>, effort: Option<String>) -> Result<()> {
        let mut info = self.chat.session.info.clone();
        let changing_model = model.is_some();
        if let Some(model) = model {
            info.model = model;
        }
        if let Some(effort) = effort {
            info.effort_overrides.insert(info.model.clone(), effort);
        }
        let settings = config::settings(&info, &self.config);
        let system_prompt = changing_model
            .then(|| config::read_system_prompt(&settings, &self.root))
            .transpose()?;
        self.chat
            .session
            .update_info(info)
            .context("Could not save chat settings")?;
        self.chat.settings = settings;
        if let Some(system_prompt) = system_prompt {
            self.chat.system_prompt = system_prompt;
        }
        Ok(())
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn record(&mut self, entry: Entry) -> Result<()> {
        self.chat
            .session
            .record(&entry)
            .context("Could not save the session event")?;
        self.emit(Event::Entry(entry));
        Ok(())
    }

    fn metric(&mut self, event: &Value) -> bool {
        if let Err(err) = self.chat.session.metric(event) {
            self.emit(Event::MetricsError(format!(
                "Could not save metrics: {err:#}"
            )));
            return false;
        }
        true
    }

    fn reload(&mut self) -> Result<()> {
        let edit = match self.chat.context.reload()? {
            None => return Ok(()),
            Some(ContextEdit::Ignored(error)) => TranscriptEdit::Ignored(error),
            Some(ContextEdit::Loaded { before, after }) => {
                self.metric(&json!({
                    "type": "context_edit",
                    "timestamp_ms": timestamp_ms(),
                    "items_before": before,
                    "items_after": after,
                }));
                self.chat.usage.clear_last();
                TranscriptEdit::Loaded { before, after }
            }
        };
        self.record(Entry::TranscriptEdit { edit })
    }

    fn fork(&mut self) -> Result<()> {
        ensure!(
            self.chat.session.persisted(),
            "Send a message before forking this chat"
        );
        if self.chat.session.begin_write()? {
            self.reload()?;
        }
        self.fork_snapshot()
    }

    fn prepare_write(&mut self) -> Result<()> {
        if !self.chat.session.begin_write()? {
            self.fork_snapshot()?;
        }
        self.reload()
    }

    fn fork_snapshot(&mut self) -> Result<()> {
        let (session, context) = self.chat.session.fork(&self.root, &self.chat.context)?;
        self.chat.usage = SessionUsage::default();
        self.emit(Event::Usage(self.chat.usage.clone()));
        self.chat.session = session;
        self.chat.context = context;
        self.emit(Event::Forked(self.chat.session.info.id));
        self.record(Entry::Notice {
            text: format!("Forked into session {}.", self.chat.session.info.id),
        })
    }

    async fn switch_chat(&mut self, id: Option<Uuid>) -> Result<OpenedChat> {
        let session = if let Some(id) = id {
            Session::open(&self.root, id, None)?
        } else {
            let (models, _) = self.openai.cached_models();
            let model = crate::openai::default_model(&models);
            Session::create(&self.root, self.chat.session.info.cwd.clone(), model)?
        };
        let (chat, view) = Chat::open(&self.root, &self.config, session)?;
        self.stop_jobs().await;
        self.mcp
            .lock()
            .await
            .switch_directory(view.info.cwd.clone())
            .await;
        self.chat = chat;
        Ok(view)
    }

    fn rewind(&mut self, prompt_id: Uuid) -> Result<()> {
        self.prepare_write()?;
        let (rewound, store) =
            self.chat
                .session
                .rewind(prompt_id, &mut self.chat.context, &mut self.chat.usage)?;
        self.chat.python_store = store;
        self.emit(Event::Rewound(rewound));
        self.emit(Event::Usage(self.chat.usage.clone()));
        Ok(())
    }

    fn append_prompt(&mut self, prompt: Prompt) -> Result<Uuid> {
        let expanded = self.chat.resources.expand_skill(&prompt.text)?;
        let prompt_id = Uuid::new_v4();
        let message = attachments::message(
            &prompt,
            expanded.as_deref().unwrap_or(&prompt.text),
            prompt_id,
        )?;
        self.prepare_write()?;
        let images = prompt
            .images
            .iter()
            .map(|image| self.chat.session.save_image(image))
            .collect::<Result<Vec<_>>>()?;
        self.record(Entry::User {
            text: prompt.text,
            prompt_id,
            timestamp_ms: timestamp_ms(),
            images,
        })?;
        self.chat.context.append(vec![message])?;
        Ok(prompt_id)
    }

    fn apply_effort(
        &mut self,
        commands: &mut UnboundedReceiver<Command>,
        deferred: &mut Option<Command>,
    ) {
        // Apply changes before each request, without reordering other commands.
        while deferred.is_none()
            && let Ok(command) = commands.try_recv()
        {
            match command {
                Command::SetEffort(effort) => self.change_settings(None, Some(effort)),
                other => *deferred = Some(other),
            }
        }
    }

    async fn prepare_mcp(&mut self, cancel: &CancellationToken) {
        // Snapshot discovery once per chat so catalog refreshes don't change the cached prefix.
        if !self.has_mcp || !self.chat.mcp_prompt.is_empty() {
            return;
        }
        if let Some((prompt, failed)) = cancel
            .run_until_cancelled(async { self.mcp.lock().await.instructions().await })
            .await
        {
            self.chat.mcp_prompt = prompt;
            if !failed.is_empty() {
                self.metric(&json!({"type": "mcp_skill_discovery_failed", "servers": failed}));
            }
        }
    }

    async fn run_tool(
        &mut self,
        call: &Value,
        cancel: &CancellationToken,
        steering: &Steering,
        work_since: &mut Instant,
    ) -> Result<ToolResult> {
        let observation = self
            .execute(call, cancel, steering)
            .await
            .unwrap_or_else(|error| {
                jobs::Observation::Activity(
                    None,
                    ToolResult::message("Tool failed", format!("{error:#}")),
                )
            });
        let result = match observation {
            jobs::Observation::Activity(code, mut result) => {
                self.activity(
                    code,
                    &mut result,
                    take_work_time(work_since, Instant::now()),
                )?;
                result
            }
            jobs::Observation::Recorded(result) => result,
        };
        Ok(result)
    }

    async fn turn(
        &mut self,
        prompt: Prompt,
        cancel: &CancellationToken,
        steering: &Steering,
        commands: &mut UnboundedReceiver<Command>,
        deferred: &mut Option<Command>,
    ) -> Result<Outcome> {
        let mut prompt_id = self.append_prompt(prompt)?;
        self.prepare_mcp(cancel).await;
        let mut work_since = Instant::now();

        loop {
            self.apply_effort(commands, deferred);
            self.collect_jobs()?;
            while !cancel.is_cancelled() {
                let Some(prompt) = steering.pending().pop_front() else {
                    break;
                };
                prompt_id = self.append_prompt(prompt)?;
                work_since = Instant::now();
            }
            self.notify_completed()?;
            let (result, recorded) = self.call_model(cancel, prompt_id, steering).await;
            let Some(result) = result else {
                self.emit(Event::ClearDraft);
                if !cancel.is_cancelled() {
                    continue;
                }
                self.record(Entry::Notice {
                    text: "Stopped the response.".to_owned(),
                })?;
                return Ok(Outcome::Cancelled);
            };
            let Response {
                final_started,
                mut items,
                usage,
                ..
            } = result?;
            let input_tokens = usage.as_ref().map(|u| u.input_tokens).filter(|n| *n > 0);
            if recorded && let Some(usage) = usage {
                self.chat.usage.add(&self.chat.session.info.model, &usage);
                self.emit(Event::Usage(self.chat.usage.clone()));
            }
            self.chat.context.accept_edit();

            let has_calls = items.iter().any(|item| item["type"] == "function_call");
            // Include the last reasoning interval, but not time streaming the final reply.
            let work_end = if has_calls {
                Instant::now()
            } else {
                final_started.unwrap_or_else(Instant::now)
            };
            for (text, commentary) in assistant_messages(&items, has_calls) {
                let work_ms = take_work_time(&mut work_since, work_end);
                self.record(Entry::Assistant {
                    text,
                    commentary,
                    work_ms,
                })?;
            }
            self.emit(Event::ClearDraft);

            self.collect_jobs()?;
            let calls = items.iter().filter(|item| item["type"] == "function_call");

            let mut results = Vec::new();
            for call in calls {
                let id = call["call_id"]
                    .as_str()
                    .context("OpenAI returned a tool call without an ID")?;
                let result = self
                    .run_tool(call, cancel, steering, &mut work_since)
                    .await?;
                let context = input_tokens.map(|input| {
                    context_status(
                        input,
                        self.openai.context_window(&self.chat.session.info.model),
                    )
                });
                results.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": result.output(context.as_deref()),
                }));
            }
            let called_tool = !results.is_empty();
            // Adopt edits made while Python ran before appending this turn's calls and results.
            self.reload()?;
            items.extend(results);
            self.chat.context.append(items)?;

            if cancel.is_cancelled() {
                return Ok(Outcome::Cancelled);
            }
            if !called_tool {
                return Ok(Outcome::Done);
            }
        }
    }

    fn instructions(&self) -> String {
        let prompt = format!(
            "The current working directory is {}. The user can see your replies and activity summaries. \
             Python is available for local work. Each Python call starts a fresh process.\n\n\
             To edit context, modify the JSON file at `transcript` (a Python pathlib.Path) in a foreground call. This private copy is applied only on success if the transcript has not changed. \
             Keep each `function_call` paired with its `function_call_output` by `call_id`.\n\n\
             To add an image, call image(path), or add an input_image part with a data URL to a user message's \
             content array in the transcript.",
            self.chat.session.info.cwd.display(),
        );
        let mut prompt = if self.chat.mcp_prompt.is_empty() {
            prompt
        } else {
            format!(
                "{prompt}\n\nMCP is available inside Python: use mcp.servers() to list servers, mcp.tools(server, query=None) to find tools by name or description, mcp.describe(server, tool) for its schema, and mcp.call(server, tool, arguments={{}}) to call it. Call returns the MCP result as a dict."
            )
        };
        if let Some(decisions) = &self.decisions {
            prompt.push_str(&decisions.instructions());
        }
        prompt.push_str("\n\n");
        prompt.push_str(self.chat.system_prompt.trim_end());
        self.chat.resources.append_instructions(&mut prompt);
        prompt.push_str(&self.chat.mcp_prompt);
        prompt
    }

    async fn request(&mut self, first_token: &mut Option<Instant>) -> Result<Response> {
        let error = match self
            .request_items(self.chat.context.items(), first_token)
            .await
        {
            Err(error) if error.is::<RejectedTranscript>() => error,
            result => return result,
        };
        let Some(fallback) = self.chat.context.fallback_items() else {
            return Err(error);
        };

        self.emit(Event::ClearDraft);
        self.emit(Event::Status(Some("Waiting")));
        let Ok(response) = self.request_items(fallback, first_token).await else {
            return Err(error);
        };

        // A failure in both versions isn't evidence that the edit caused it.

        let saved = self.chat.context.revert_edit()?;
        self.record(Entry::TranscriptEdit {
            edit: TranscriptEdit::Restored {
                saved,
                error: format!("{error:#}"),
            },
        })?;
        Ok(response)
    }

    async fn request_items(
        &self,
        items: &[Value],
        first_token: &mut Option<Instant>,
    ) -> Result<Response> {
        let model = &self.chat.session.info.model;
        if let Some(window) = self.openai.context_window(model).filter(|w| *w > 0) {
            let estimate = items.iter().map(estimated_tokens).sum::<u64>()
                + self.instructions().len() as u64 / 4;
            let last = if self.chat.usage.model == *model {
                self.chat.usage.last_input
            } else {
                0
            };
            ensure!(
                estimate.max(last) < window,
                "Context may exceed the {window}-token window. Rewind or shorten the transcript before retrying."
            );
        }
        // Stay inside this request so completed tool calls aren't replayed.
        for (delay_secs, status) in STREAM_RETRIES {
            match self.stream_response(items, first_token).await {
                Err(error) if error.is::<InterruptedStream>() => {
                    self.emit(Event::ClearDraft);
                    self.emit(Event::Status(Some(status)));
                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                    self.emit(Event::Status(Some("Waiting")));
                }
                result => return result,
            }
        }

        self.stream_response(items, first_token).await
    }

    async fn stream_response(
        &self,
        items: &[Value],
        first_token: &mut Option<Instant>,
    ) -> Result<Response> {
        let prompt = self.instructions();
        let mut activity = "Waiting";
        let mut set_activity = |label| {
            if activity != label {
                self.emit(Event::Status(Some(label)));
                activity = label;
            }
        };
        self.openai
            .respond(
                &self.chat.session.info,
                &self.chat.settings,
                &prompt,
                items,
                first_token,
                |delta| match delta {
                    ResponseDelta::ReasoningStarted => set_activity("Thinking"),
                    ResponseDelta::ReasoningFinished => set_activity("Waiting"),
                    ResponseDelta::MessageStarted(phase) => {
                        self.emit(Event::MessageStarted(phase));
                    }
                    ResponseDelta::Text(text) => {
                        set_activity("Working");
                        self.emit(Event::Delta(text));
                    }
                    ResponseDelta::GeneratingTool => set_activity("Working"),
                },
            )
            .await
    }
}

fn context_status(input: u64, window: Option<u64>) -> String {
    fn count(n: u64) -> String {
        let mut digits = n.to_string();
        for index in (1..digits.len()).rev().skip(2).step_by(3) {
            digits.insert(index, ',');
        }
        digits
    }

    let used = count(input);
    match window {
        Some(limit) => {
            let percent = bare_proto::percent(input, limit);
            format!(
                "Context (last request): {used} / {} tokens ({percent}%)",
                count(limit)
            )
        }
        None => format!("Context (last request): {used} tokens"),
    }
}

fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn take_work_time(since: &mut Instant, now: Instant) -> u64 {
    now.duration_since(std::mem::replace(since, now))
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn assistant_messages(items: &[Value], has_calls: bool) -> Vec<(String, bool)> {
    let messages: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "message" && item["role"] == "assistant")
        .filter_map(|message| {
            let text = message["content"]
                .as_array()?
                .iter()
                .filter_map(|part| match part["type"].as_str() {
                    Some("output_text") => part["text"].as_str(),
                    Some("refusal") => part["refusal"].as_str(),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.trim().is_empty()).then_some((text, message["phase"].as_str()))
        })
        .collect();
    let has_final = messages
        .iter()
        .any(|(_, phase)| *phase != Some("commentary"));
    messages
        .into_iter()
        .map(|(text, phase)| {
            let commentary = has_calls || (phase == Some("commentary") && has_final);
            (text, commentary)
        })
        .collect()
}

// Rough preflight, not a tokenizer. Never count image base64 or encrypted reasoning as text.
fn estimated_tokens(item: &Value) -> u64 {
    match item {
        Value::Array(a) => a.iter().map(estimated_tokens).sum(),
        Value::Object(o) => o
            .iter()
            .map(|(key, value)| match key.as_str() {
                "image_url" => 1024,
                "encrypted_content" => 0,
                _ => estimated_tokens(value),
            })
            .sum(),
        Value::String(text) => text.len() as u64 / 4,
        _ => 0,
    }
}
