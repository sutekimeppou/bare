use bare_core::{config, openai::OpenAi, session::Session};
use bare_mcp as mcp;
use bare_runtime as runner;
use bare_tui as tui;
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

    let config = config::load(&root)?;
    let key_env = config
        .decision_models
        .openai
        .as_ref()
        .and_then(|p| p.api_key_env.as_deref());
    if let Some(Command::Python(command)) = args.command {
        return runner::python_cli(&root, command, key_env).await;
    }

    if let Some(Command::Mcp(command)) = args.command {
        return mcp::Mcp::new(root, std::env::current_dir()?, config.mcp_servers, key_env)?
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
    let app = bare_core::start(openai, root.clone(), args.resume, args.model, config)?;
    let view = tui::View::new(app.chat, root.clone(), app.models, app.commands);
    let result = tui::run(view, app.events).await;
    app.worker.await.context("The agent stopped unexpectedly")?;
    if let Some(id) = result?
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
