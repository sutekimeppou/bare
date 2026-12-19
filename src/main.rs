mod agent;
mod app;
mod auth;
mod bridge;
mod chat;
mod claude;
mod commands;
mod config;
mod decisions;
mod mcp;
mod openai;
mod process;
mod provider;
mod resources;
mod runtime;
mod session;
mod storage;
mod tui;

use openai::OpenAi;
use session::Session;
use std::io::IsTerminal as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};

use uuid::Uuid;

#[derive(Parser)]
#[command(version, about = "A fullscreen coding agent with Python execution")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Open an existing chat by its session ID.
    #[arg(long)]
    resume: Option<Uuid>,

    /// Use this directory for Bare state instead of `BARE_HOME` or ~/.bare.
    #[arg(long)]
    home: Option<PathBuf>,

    /// Select a model by the ID shown in `bare models`.
    #[arg(long)]
    model: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    ToolInventory,
    /// Connect your `ChatGPT` subscription in a browser.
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
    Python(runtime::PythonCli),
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if matches!(args.command, Some(Command::ToolInventory)) {
        return claude::inventory();
    }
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

    let config = config::load(&root)?;
    let key_env = config
        .decision_models
        .openai
        .as_ref()
        .and_then(|p| p.api_key_env.as_deref());
    if let Some(Command::Python(command)) = args.command {
        return runtime::python_cli(&root, command, key_env).await;
    }

    if let Some(Command::Mcp(command)) = args.command {
        return mcp::Mcp::new(root, std::env::current_dir()?, config.mcp_servers, key_env)?
            .cli(command)
            .await;
    }

    if matches!(args.command, Some(Command::Login)) {
        return OpenAi::new(&root)?.login().await;
    }
    let providers = provider::Providers::new(&root, &config)?;
    if matches!(args.command, Some(Command::Models)) {
        for model in providers.models(&std::env::current_dir()?).await? {
            println!("{}", model.slug);
        }
        return Ok(());
    }

    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Bare needs an interactive terminal."
    );
    if let Some(id) = app::run(providers, root.clone(), args.resume, args.model, config).await?
        && Some(id) != args.resume
    {
        let mut command = format!("bare --resume {id}");
        if custom_home {
            command.push_str(" --home ");
            command.push_str(&shlex::try_quote(&root.to_string_lossy())?);
        }
        println!("{command}");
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

fn now() -> std::time::Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

fn timestamp_ms() -> u64 {
    now().as_millis().try_into().unwrap_or(u64::MAX)
}

fn recover<T>(result: std::sync::LockResult<T>) -> T {
    result.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn expand_home(value: &str) -> PathBuf {
    if let Some(path) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(path);
    }
    PathBuf::from(value)
}
