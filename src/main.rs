mod activity;
mod agent;
mod attachments;
mod auth;
mod commands;
mod config;
mod mcp;
mod openai;
mod program_resume;
mod resources;
mod runner;
mod session;
mod tui;

use std::io::IsTerminal as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::openai::OpenAi;
use crate::session::Session;

#[derive(Parser)]
#[command(version, about = "A fullscreen coding agent with one Python tool")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Open an existing chat by its session ID.
    #[arg(long)]
    resume: Option<Uuid>,

    /// Use this directory for Bare state instead of BARE_HOME or ~/.bare.
    #[arg(long)]
    home: Option<PathBuf>,

    /// Select a model by the ID shown in `bare models`.
    #[arg(long)]
    model: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Connect your ChatGPT subscription in a browser.
    Login,
    /// List the models available on your subscription.
    Models,
    /// List saved sessions and working directories.
    Sessions,
    /// Inspect configured MCP servers and manage OAuth sign-in.
    #[command(subcommand)]
    Mcp(mcp::Cli),
    /// Manage packages for Bare's Python tool.
    #[command(subcommand)]
    Python(runner::PythonCli),
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let custom_home = args.home.is_some();
    let root = bare_home(args.home)?;

    if matches!(args.command, Some(Command::Sessions)) {
        for session in Session::list(&root)? {
            println!(
                "{}\t{}\t{}",
                session.id,
                session.model,
                session.cwd.display()
            );
        }
        return Ok(());
    }

    if let Some(Command::Python(command)) = args.command {
        return runner::python_cli(&root, command).await;
    }

    let mut config = config::Config::load(&root)?;
    if let Some(Command::Mcp(command)) = args.command {
        return mcp::Mcp::new(root, std::env::current_dir()?, config.mcp_servers)?
            .cli(command)
            .await;
    }

    let openai = OpenAi::new(&root)?;
    match args.command {
        Some(Command::Login) => return openai.login().await,
        Some(Command::Models) => {
            for model in openai.models().await? {
                println!("{}", model.slug);
            }
            return Ok(());
        }
        Some(Command::Sessions | Command::Mcp(_) | Command::Python(_)) => unreachable!(),
        None => {}
    }

    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Bare needs an interactive terminal."
    );
    openai.auth.check()?;
    let (models, catalog_fresh) = openai.cached_models();

    let session = match args.resume {
        Some(id) => Session::open(&root, id, args.model)?,
        None => {
            let model = args.model.unwrap_or_else(|| openai::default_model(&models));
            Session::create(&root, std::env::current_dir()?, model)?
        }
    };
    ensure!(
        session.info.cwd.is_dir(),
        "Session directory no longer exists: {}",
        session.info.cwd.display()
    );

    let settings = session.info.settings(&config);
    let mcp = mcp::Mcp::new(
        root.clone(),
        session.info.cwd.clone(),
        std::mem::take(&mut config.mcp_servers),
    )?;
    let usage = session.usage()?;
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let info = session.info.clone();
    let openai = Arc::new(openai);
    let refresh_events = event_tx.downgrade();
    let (agent, history) = agent::Agent::new(
        openai.clone(),
        root.clone(),
        session,
        config,
        usage.clone(),
        mcp,
        event_tx,
    )?;
    let catalog_refresh = (!catalog_fresh).then(|| {
        tokio::spawn(async move {
            if let Ok(models) = openai.models().await
                && let Some(events) = refresh_events.upgrade()
            {
                let _ = events.send(agent::Event::Models(models));
            }
        })
    });
    let worker = tokio::spawn(agent.run(command_rx));
    let result = tui::run(
        tui::View::new(
            info,
            root.clone(),
            history,
            settings.reasoning_effort,
            usage,
            models,
            commands,
        ),
        events,
    )
    .await;
    if let Some(refresh) = catalog_refresh {
        refresh.abort();
    }
    worker.await.context("The agent stopped unexpectedly")?;
    if let Some(id) = result? {
        let mut command = format!("bare --resume {id}");
        if custom_home {
            command.push_str(" --home ");
            command.push_str(&shlex::try_quote(&root.to_string_lossy())?);
        }
        println!("Resume this session:\n{command}");
    }
    Ok(())
}

fn bare_home(home: Option<PathBuf>) -> Result<PathBuf> {
    let dir = match home.or_else(|| std::env::var_os("BARE_HOME").map(PathBuf::from)) {
        Some(dir) => dir,
        None => {
            PathBuf::from(std::env::var_os("HOME").context("Set HOME or BARE_HOME")?).join(".bare")
        }
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir.canonicalize()?)
}
