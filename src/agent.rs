use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::attachments::Prompt;
use crate::config::{Config, ModelSettings};
use crate::mcp::{self, AuthAction, Mcp};
use crate::openai::{
    InterruptedStream, MessagePhase, Model, OpenAi, RejectedTranscript, Response, ResponseDelta,
};
use crate::resources::{Resources, Skill};
use crate::runner::{self, ToolResult};
use crate::session::{
    ContextEdit, Entry, ModelContext, Rewound, Session, SessionInfo, SessionUsage,
};

pub type Steering = Arc<Mutex<VecDeque<Prompt>>>;

const STREAM_RETRIES: [(u64, &str); 3] = [
    (2, "Retrying (1/3)"),
    (4, "Retrying (2/3)"),
    (8, "Retrying (3/3)"),
];

pub enum Command {
    Send {
        prompt: Prompt,
        cancel: CancellationToken,
        steering: Steering,
    },
    SetModel(String),
    SetEffort(String),
    Fork,
    SwitchChat(Option<Uuid>),
    Rewind(usize),
    Mcp(String, mcp::Action),
    McpAuth(String, AuthAction),
}

pub enum Event {
    Entry(Entry),
    Mcp(std::collections::BTreeMap<String, mcp::Monitor>),
    McpAuth(Option<String>, String),
    McpAuthUrl(String),
    Skills(Vec<Skill>),
    Models(Vec<Model>),
    MessageStarted(Option<MessagePhase>),
    Delta(String),
    ClearDraft,
    Status(Option<&'static str>),
    Usage(SessionUsage),
    SettingsChanged {
        model: String,
        effort: Option<String>,
    },
    SettingsError(String),
    MetricsError(String),
    Forked(Uuid),
    ChatResult(Box<Result<OpenedChat>>),
    Rewound(Rewound),
    Finished(Outcome),
}

pub struct OpenedChat {
    pub info: SessionInfo,
    pub history: Vec<Entry>,
    pub usage: SessionUsage,
    pub effort: Option<String>,
    pub skills: Vec<Skill>,
}

pub enum Outcome {
    Done,
    Cancelled,
    Failed,
}

#[derive(Deserialize)]
struct PythonArguments {
    code: String,
}

impl PythonArguments {
    fn parse(call: &Value) -> serde_json::Result<Self> {
        serde_json::from_str(call["arguments"].as_str().unwrap_or_default())
    }
}

pub struct Agent {
    openai: Arc<OpenAi>,
    root: PathBuf,
    session: Session,
    context: ModelContext,
    resources: Resources,
    config: Config,
    settings: ModelSettings,
    system_prompt: String,
    usage: SessionUsage,
    mcp: Mcp,
    python_store: Option<String>,
    events: UnboundedSender<Event>,
}

impl Agent {
    pub fn new(
        openai: Arc<OpenAi>,
        root: PathBuf,
        mut session: Session,
        config: Config,
        usage: SessionUsage,
        mcp: Mcp,
        events: UnboundedSender<Event>,
    ) -> Result<(Self, Vec<Entry>)> {
        let settings = session.info.settings(&config);
        let system_prompt = settings.read_system_prompt(&root)?;
        let context = session.context()?;
        let history = session.history()?;
        session.release();
        let python_store = crate::session::python_store(&history);
        let resources = Resources::load(&root, &session.info.cwd);
        let agent = Self {
            openai,
            root,
            session,
            context,
            resources,
            config,
            settings,
            system_prompt,
            usage,
            mcp,
            python_store,
            events,
        };
        Ok((agent, history))
    }

    pub async fn run(mut self, mut commands: UnboundedReceiver<Command>) {
        self.mcp.start_connections();
        self.emit(Event::Mcp(self.mcp.monitors()));
        self.emit(Event::Skills(self.resources.skills().cloned().collect()));

        let mut login: Option<(String, tokio_util::task::AbortOnDropHandle<Result<bool>>)> = None;
        let mut deferred = None;
        loop {
            let command = match deferred.take() {
                Some(command) => command,
                None => tokio::select! {
                    command = commands.recv() => match command {
                        Some(command) => command,
                        None => break,
                    },
                    result = async { (&mut login.as_mut().unwrap().1).await }, if login.is_some() => {
                        let (name, _) = login.take().unwrap();
                        let message = match result {
                            Ok(Ok(true)) => {
                                self.mcp.manage(&name, mcp::Action::Reconnect).await;
                                self.emit(Event::Mcp(self.mcp.monitors()));
                                format!("Signed in to {name}")
                            }
                            Ok(Ok(false)) => format!("{name} allows unauthenticated connections"),
                            Ok(Err(error)) => format!("{name} sign-in failed: {error}"),
                            Err(_) => format!("{name} sign-in stopped"),
                        };
                        self.emit(Event::McpAuth(None, message));
                        continue;
                    }
                },
            };
            let result = match command {
                Command::Send {
                    prompt,
                    cancel,
                    steering,
                } => {
                    self.turn(prompt, &cancel, &steering, &mut commands, &mut deferred)
                        .await
                }
                Command::McpAuth(name, action) => {
                    let events = self.events.clone();
                    let message = match action {
                        AuthAction::Cancel => {
                            if let Some((_, task)) = login.take() {
                                task.abort();
                                let _ = task.await;
                            }
                            "Sign-in cancelled".into()
                        }
                        _ if login.is_some() => "Another sign-in is in progress".into(),
                        AuthAction::Login => match self.mcp.login(&name, move |url| {
                            events
                                .send(Event::McpAuthUrl(url.to_owned()))
                                .map_err(|_| anyhow::anyhow!("The interface closed"))
                        }) {
                            Ok(flow) => {
                                let task =
                                    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(flow));
                                login = Some((name.clone(), task));
                                format!("Preparing sign-in for {name}")
                            }
                            Err(error) => format!("{name} sign-in failed: {error}"),
                        },
                        AuthAction::Logout => match self.mcp.logout(&name).await {
                            Ok(()) => {
                                self.mcp.manage(&name, mcp::Action::Reconnect).await;
                                self.emit(Event::Mcp(self.mcp.monitors()));
                                format!("Signed out of {name}")
                            }
                            Err(error) => format!("{name} sign-out failed: {error}"),
                        },
                    };
                    self.emit(Event::McpAuth(
                        login.as_ref().map(|(name, _)| name.clone()),
                        message,
                    ));
                    continue;
                }
                Command::Mcp(name, action) => {
                    self.mcp.manage(&name, action).await;
                    self.emit(Event::Mcp(self.mcp.monitors()));
                    continue;
                }
                Command::SetModel(model) => {
                    self.change_settings(Some(model), None);
                    self.session.release();
                    continue;
                }
                Command::SetEffort(effort) => {
                    self.change_settings(None, Some(effort));
                    self.session.release();
                    continue;
                }
                Command::SwitchChat(id) => {
                    let result = self.switch_chat(id).await;
                    self.emit(Event::ChatResult(Box::new(result)));
                    continue;
                }
                Command::Fork => self.fork().map(|()| Outcome::Done),
                Command::Rewind(index) => self.rewind(index).map(|()| Outcome::Done),
            };
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.emit(Event::ClearDraft);
                    let entry = Entry::Notice {
                        text: format!("{error:#}"),
                    };
                    if self.session.is_writing() && self.session.record(&entry).is_err() {
                        self.emit(Event::Status(Some("Could not save the session")));
                    }
                    self.emit(Event::Entry(entry));
                    Outcome::Failed
                }
            };
            self.session.release();
            self.emit(Event::Finished(outcome));
        }
        self.mcp.close().await;
    }

    fn change_settings(&mut self, model: Option<String>, effort: Option<String>) {
        match self.save_settings(model, effort) {
            Ok(()) => self.emit(Event::SettingsChanged {
                model: self.session.info.model.clone(),
                effort: self.settings.reasoning_effort.clone(),
            }),
            Err(error) => self.emit(Event::SettingsError(format!("{error:#}"))),
        }
    }

    fn save_settings(&mut self, model: Option<String>, effort: Option<String>) -> Result<()> {
        let mut info = self.session.info.clone();
        let system_prompt = if let Some(model) = model {
            info.model = model;
            Some(info.settings(&self.config).read_system_prompt(&self.root)?)
        } else {
            None
        };
        if let Some(effort) = effort {
            info.effort_overrides.insert(info.model.clone(), effort);
        }

        let settings = info.settings(&self.config);
        self.session
            .update_info(info)
            .context("Could not save chat settings")?;
        self.settings = settings;
        if let Some(system_prompt) = system_prompt {
            self.system_prompt = system_prompt;
        }
        Ok(())
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn record(&mut self, entry: Entry) -> Result<()> {
        self.session
            .record(&entry)
            .context("Could not save the session event")?;
        self.emit(Event::Entry(entry));
        Ok(())
    }

    fn metric(&self, event: Value) -> bool {
        if let Err(err) = self.session.metric(&event) {
            self.emit(Event::MetricsError(format!(
                "Could not save metrics: {err:#}"
            )));
            return false;
        }
        true
    }

    fn reload(&mut self) -> Result<()> {
        let text = match self.context.reload()? {
            None => return Ok(()),
            Some(ContextEdit::Ignored(error)) => format!("Ignored transcript edit: {error}"),
            Some(ContextEdit::Loaded { before, after }) => {
                self.metric(json!({
                    "type": "context_edit",
                    "timestamp_ms": timestamp_ms(),
                    "items_before": before,
                    "items_after": after,
                }));
                format!("Loaded transcript edit ({before} → {after} items).")
            }
        };
        self.record(Entry::Notice { text })
    }

    fn fork(&mut self) -> Result<()> {
        if self.session.begin_write()? {
            self.reload()?;
        }
        self.fork_snapshot()
    }

    fn prepare_write(&mut self) -> Result<()> {
        if !self.session.begin_write()? {
            self.fork_snapshot()?;
        }
        self.reload()
    }

    fn fork_snapshot(&mut self) -> Result<()> {
        let (session, context) = self.session.fork(&self.root, &self.context)?;
        self.usage = SessionUsage::default();
        self.emit(Event::Usage(self.usage.clone()));
        self.session = session;
        self.context = context;
        self.emit(Event::Forked(self.session.info.id));
        self.record(Entry::Notice {
            text: format!("Forked into session {}.", self.session.info.id),
        })
    }

    async fn switch_chat(&mut self, id: Option<Uuid>) -> Result<OpenedChat> {
        let mut session = match id {
            Some(id) => Session::open(&self.root, id, None)?,
            None => {
                let (models, _) = self.openai.cached_models();
                let model = crate::openai::default_model(&models);
                Session::create(&self.root, self.session.info.cwd.clone(), model)?
            }
        };
        let info = session.info.clone();
        ensure!(
            info.cwd.is_dir(),
            "Session directory no longer exists: {}",
            info.cwd.display()
        );

        let history = session.history()?;
        let usage = session.usage()?;
        let context = session.context()?;
        session.release();
        let settings = info.settings(&self.config);
        let system_prompt = settings.read_system_prompt(&self.root)?;
        let resources = Resources::load(&self.root, &info.cwd);
        let skills = resources.skills().cloned().collect();
        let effort = settings.reasoning_effort.clone();

        self.mcp.switch_directory(info.cwd.clone()).await;
        self.session = session;
        self.context = context;
        self.resources = resources;
        self.settings = settings;
        self.system_prompt = system_prompt;
        self.usage = usage.clone();
        self.python_store = crate::session::python_store(&history);
        Ok(OpenedChat {
            info,
            history,
            usage,
            effort,
            skills,
        })
    }

    fn rewind(&mut self, index: usize) -> Result<()> {
        self.prepare_write()?;
        let rewound = self
            .session
            .rewind(index, &mut self.context, &mut self.usage)?;
        self.python_store = crate::session::python_store(&rewound.history);
        self.emit(Event::Rewound(rewound));
        self.emit(Event::Usage(self.usage.clone()));
        Ok(())
    }

    fn append_prompt(&mut self, prompt: Prompt) -> Result<Uuid> {
        let expanded = self.resources.expand_skill(&prompt.text)?;
        let prompt_id = Uuid::new_v4();
        let message =
            prompt.message(expanded.as_deref().unwrap_or(&prompt.text), Some(prompt_id))?;
        self.prepare_write()?;
        let images = prompt
            .images
            .iter()
            .map(|image| self.session.save_image(image))
            .collect::<Result<Vec<_>>>()?;
        self.record(Entry::User {
            text: prompt.text,
            prompt_id: Some(prompt_id),
            timestamp_ms: Some(timestamp_ms() as u64),
            images,
        })?;
        self.context.append(vec![message])?;
        Ok(prompt_id)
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
        let mut work_since = Instant::now();

        loop {
            self.reload()?;
            // Apply changes before each request, without reordering other commands.
            while deferred.is_none()
                && let Ok(command) = commands.try_recv()
            {
                match command {
                    Command::SetEffort(effort) => self.change_settings(None, Some(effort)),
                    other => *deferred = Some(other),
                }
            }
            self.emit(Event::Status(Some("Waiting")));
            let timestamp = timestamp_ms();
            let started = Instant::now();
            let mut first_token = None;
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                result = self.request(&mut first_token) => Some(result),
            };
            let (status, response) = match &result {
                Some(Ok(response)) => ("completed", Some(response)),
                Some(Err(_)) => ("failed", None),
                None => ("cancelled", None),
            };
            let recorded = self.metric(json!({
                "type": "model_call",
                "timestamp_ms": timestamp,
                "duration_ms": started.elapsed().as_millis(),
                "ttft_ms": first_token.map(|t| t.duration_since(started).as_millis()),
                "prompt_id": prompt_id,
                "model": self.session.info.model,
                "reasoning_effort": self.settings.reasoning_effort,
                "tier": response.and_then(|r| r.tier.as_ref()),
                "status": status,
                "usage": response.and_then(|r| r.usage.as_ref()),
            }));
            let Some(result) = result else {
                self.emit(Event::ClearDraft);
                self.record(Entry::Notice {
                    text: "Stopped the response.".to_owned(),
                })?;
                return Ok(Outcome::Cancelled);
            };
            let Response {
                final_started,
                mut items,
                usage,
                tier,
            } = result?;
            let input_tokens = usage.as_ref().map(|u| u.input_tokens).filter(|n| *n > 0);
            if recorded && let Some(usage) = usage {
                self.usage.add(&self.session.info.model, usage, tier);
                self.emit(Event::Usage(self.usage.clone()));
            }
            self.context.accept_edit()?;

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

            let calls = items.iter().filter(|item| item["type"] == "function_call");

            let mut results = Vec::new();
            for call in calls {
                let id = call["call_id"]
                    .as_str()
                    .context("OpenAI returned a tool call without an ID")?;
                let (code, result) = self.execute(call, cancel).await;
                let context = input_tokens.map(|input| {
                    context_status(input, self.openai.context_window(&self.session.info.model))
                });
                results.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": result.output(context.as_deref()),
                }));
                self.record(Entry::Activity {
                    summary: result.summary,
                    actions: result.actions,
                    detail: result.detail,
                    work_ms: take_work_time(&mut work_since, Instant::now()),
                    code,
                    mcp_calls: result.mcp_calls,
                    python_store: result.python_store.clone(),
                })?;
                if let Some(snapshot) = result.python_store {
                    self.python_store = Some(snapshot);
                }
            }

            let called_tool = !results.is_empty();
            // Adopt edits made while Python ran before appending this turn's calls and results.
            self.reload()?;
            items.extend(results);
            self.context.append(items)?;

            if cancel.is_cancelled() {
                return Ok(Outcome::Cancelled);
            }
            if !called_tool {
                return Ok(Outcome::Done);
            }

            // The assistant's tool call and result must precede the steering message.
            let next = steering.lock().unwrap().pop_front();
            if let Some(prompt) = next {
                prompt_id = self.append_prompt(prompt)?;
                work_since = Instant::now();
            }
        }
    }

    fn instructions(&self) -> String {
        let prompt = format!(
            "The current working directory is {}. The user can see your replies and activity summaries. \
             Python is available for local work. Each Python call starts a fresh process.\n\n\
             You are responsible for managing your context. You can edit it directly at {}. \
             Prune or summarize when tool outputs consume a substantial portion of your context or as \
             context usage approaches 85–90%.\n\n\
             To add an image, call image(path), or add an input_image part with a data URL to a user message's \
             content array in the transcript.",
            self.session.info.cwd.display(),
            self.context.path().display(),
        );
        let mut prompt = if self.mcp.configured() {
            format!(
                "{prompt}\n\nMCP is available inside Python: use mcp.servers() to list servers, mcp.tools(server, query=None) to find tools by name or description, mcp.describe(server, tool) for its schema, and mcp.call(server, tool, arguments={{}}) to call it. Call returns the MCP result as a dict. Print only what you need."
            )
        } else {
            prompt
        };
        prompt.push_str("\n\n");
        prompt.push_str(self.system_prompt.trim_end());
        self.resources.append_instructions(&mut prompt);
        self.mcp.append_server_instructions(&mut prompt);
        prompt
    }

    async fn request(&mut self, first_token: &mut Option<Instant>) -> Result<Response> {
        self.mcp.collect_connections().await;
        let error = match self.request_items(self.context.items(), first_token).await {
            Err(error) if error.is::<RejectedTranscript>() => error,
            result => return result,
        };
        let Some(fallback) = self.context.fallback_items() else {
            return Err(error);
        };

        self.emit(Event::ClearDraft);
        self.emit(Event::Status(Some("Waiting")));
        let Ok(response) = self.request_items(fallback, first_token).await else {
            return Err(error);
        };

        // A failure in both versions isn't evidence that the edit caused it.
        let message = if self.context.revert_edit()? {
            "Restored the previous transcript."
        } else {
            "Used the previous transcript for this response; kept a newer edit."
        };
        self.record(Entry::Notice {
            text: format!("{message} {error:#}"),
        })?;
        Ok(response)
    }

    async fn request_items(
        &self,
        items: &[Value],
        first_token: &mut Option<Instant>,
    ) -> Result<Response> {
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
                &self.session.info,
                &self.settings,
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

    async fn execute(
        &mut self,
        call: &Value,
        cancel: &CancellationToken,
    ) -> (Option<String>, ToolResult) {
        if call["name"] != "python" {
            return (
                None,
                ToolResult::message("Tool unavailable", "Bare only provides the python tool."),
            );
        }
        let args = match PythonArguments::parse(call) {
            Ok(args) => args,
            Err(error) => {
                return (
                    None,
                    ToolResult::message("Invalid Python call", error.to_string()),
                );
            }
        };

        self.emit(Event::Status(Some("Running")));
        let result = match runner::run(
            args.code.clone(),
            &self.session.info.cwd,
            &self.root,
            self.context.path(),
            cancel,
            &mut self.mcp,
            self.python_store.as_deref(),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => ToolResult::message("Python failed", format!("{error:#}")),
        };
        (Some(args.code), result)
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
            let percent = input as f64 * 100.0 / limit as f64;
            format!(
                "Context (last request): {used} / {} tokens ({percent:.1}%)",
                count(limit)
            )
        }
        None => format!("Context (last request): {used} tokens"),
    }
}

fn timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn take_work_time(since: &mut Instant, now: Instant) -> u64 {
    now.duration_since(std::mem::replace(since, now))
        .as_millis() as u64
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
