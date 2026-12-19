use crate::{
    agent,
    chat::{
        Entry, Image, MessagePhase, Model, Prompt, Rewound, SavedChat, SessionInfo, SessionUsage,
    },
    config::Config,
    mcp::{self, AuthAction, McpServerView},
    provider::Providers,
    session::Session,
    tui,
};
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use uuid::Uuid;

pub enum ImageSource {
    File(PathBuf),
    Clipboard,
}

pub enum Paste {
    Recall(Vec<Image>),
    Image(Vec<u8>),
    Text(String),
}

#[derive(Clone, Default)]
pub struct Steering {
    queue: Arc<Mutex<VecDeque<Prompt>>>,
    wake: Arc<tokio::sync::Notify>,
}

impl Steering {
    pub fn pending(&self) -> std::sync::MutexGuard<'_, VecDeque<Prompt>> {
        crate::recover(self.queue.lock())
    }

    pub fn push(&self, prompt: Prompt) {
        self.pending().push_back(prompt);
        self.wake.notify_one();
    }

    pub async fn ready(&self) {
        while self.pending().is_empty() {
            self.wake.notified().await;
        }
    }
}

pub struct BackgroundTask {
    pub task: tokio::task::AbortHandle,
    pub id: u64,
    pub code: String,
    pub capture: Arc<crate::runtime::Capture>,
    pub cancel: tokio_util::sync::CancellationToken,
}

pub enum Command {
    LoadMcp,
    Send {
        prompt: Prompt,
        cancel: tokio_util::sync::CancellationToken,
        steering: Steering,
    },
    Wake {
        cancel: tokio_util::sync::CancellationToken,
        steering: Steering,
    },
    SetModel(String),
    SetEffort(String),
    Fork,
    SwitchChat(Option<Uuid>),
    Rewind(Uuid),
    Mcp(String, mcp::Action),
    McpAuth(String, AuthAction),
}

pub enum Event {
    Background(BackgroundTask),
    Wake,
    Chats(Result<(Vec<SavedChat>, usize)>),
    Attached(Uuid, Result<Paste>),
    Entry(Entry),
    Mcp(BTreeMap<String, McpServerView>),
    McpTools(String, u64, Result<Vec<rmcp::model::Tool>>),
    McpAuth(Option<String>, String),
    McpAuthUrl(String),
    Models(Vec<Model>),
    MessageStarted(Option<MessagePhase>),
    Delta(String),
    ClearDraft,
    Status(Option<&'static str>),
    Usage(SessionUsage),
    Settings {
        model: Option<String>,
        effort: Result<Option<String>>,
    },
    MetricsError(String),
    Forked(Uuid),
    ChatResult(Box<Result<OpenedChat>>),
    Rewound(Rewound),
    Finished(Outcome),
}

pub struct OpenedChat {
    pub persisted: bool,
    pub info: SessionInfo,
    pub history: Vec<Entry>,
    pub usage: SessionUsage,
    pub effort: Option<String>,
    pub command_items: Vec<crate::commands::CommandItem>,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Done,
    Cancelled,
    Failed,
}

pub async fn run(
    providers: Providers,
    root: PathBuf,
    resume: Option<Uuid>,
    model: Option<String>,
    config: Config,
) -> Result<Option<Uuid>> {
    let (models, catalog_fresh) = providers.cached_models();

    let session = if let Some(id) = resume {
        Session::open(&root, id, model)?
    } else {
        let model = model.unwrap_or_else(|| providers.default_model(&models));
        Session::create(&root, std::env::current_dir()?, model)
    };
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let cwd = session.info.cwd.clone();
    let providers = Arc::new(providers);
    let local_events = event_tx.downgrade();
    let refresh_events = local_events.clone();
    let (agent, chat) =
        agent::Agent::new(providers.clone(), root.clone(), session, config, event_tx)?;
    let catalog_refresh = (!catalog_fresh).then(|| {
        tokio::spawn(async move {
            if let Ok(models) = providers.models(&cwd).await
                && let Some(events) = refresh_events.upgrade()
            {
                let _ = events.send(Event::Models(models));
            }
        })
    });
    let worker = tokio::spawn(async move {
        let _refresh = catalog_refresh.map(tokio_util::task::AbortOnDropHandle::new);
        agent.run(command_rx).await;
    });
    let view = tui::View::new(chat, root, models, commands, local_events);
    let result = tui::run(view, events).await;
    worker.await.context("The agent stopped unexpectedly")?;
    result
}
