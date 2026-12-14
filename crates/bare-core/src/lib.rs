#![expect(
    clippy::missing_errors_doc,
    reason = "Internal workspace APIs; repository policy excludes documentation"
)]
mod agent;
mod bridge;
pub mod config;
mod decisions;
pub mod openai;
mod resources;
pub mod session;
pub use bare_proto::Event;

use anyhow::Result;
use bare_proto::{Command, Config, Model, OpenedChat};
use openai::OpenAi;
use session::Session;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub struct App {
    pub chat: OpenedChat,
    pub models: Vec<Model>,
    pub commands: mpsc::UnboundedSender<Command<CancellationToken>>,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub worker: tokio::task::JoinHandle<()>,
}

pub fn start(
    openai: OpenAi,
    root: PathBuf,
    resume: Option<Uuid>,
    model: Option<String>,
    config: Config,
) -> Result<App> {
    openai.auth.check()?;
    let (models, catalog_fresh) = openai.cached_models();

    let session = if let Some(id) = resume {
        Session::open(&root, id, model)?
    } else {
        let model = model.unwrap_or_else(|| openai::default_model(&models));
        Session::create(&root, std::env::current_dir()?, model)?
    };
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let openai = Arc::new(openai);
    let refresh_events = event_tx.downgrade();
    let (agent, chat) = agent::Agent::new(openai.clone(), root, session, config, event_tx)?;
    let catalog_refresh = (!catalog_fresh).then(|| {
        tokio::spawn(async move {
            if let Ok(models) = openai.models().await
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
    Ok(App {
        chat,
        models,
        commands,
        events,
        worker,
    })
}
