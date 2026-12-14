use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tokio::process::Command;

const VERSION: &str = "3.13.18";
const UV: &str = "0.13.12";
const DOWNLOADS: &str = "https://releases.astral.sh/github/uv/releases/download";

#[derive(Subcommand)]
pub enum Cli {
    /// Install packages for use in the Python tool.
    Add {
        #[arg(required = true)]
        packages: Vec<String>,
    },
}

pub async fn cli(root: &Path, command: Cli, hidden_env: Option<&str>) -> Result<()> {
    let Cli::Add { packages } = command;
    let interpreter = interpreter(root, hidden_env).await?;
    let status = uv(root, hidden_env)
        .await?
        .args(["pip", "install", "--only-binary", ":all:", "--python"])
        .arg(interpreter)
        .arg("--")
        .args(packages)
        .status()
        .await
        .context("Could not start uv")?;
    ensure!(status.success(), "uv pip install exited with {status}");
    Ok(())
}

pub(super) async fn interpreter(root: &Path, hidden_env: Option<&str>) -> Result<PathBuf> {
    let runtime = root.join(format!("python-{VERSION}"));
    let executable = runtime.join("bin/python3");
    if !executable.is_file() {
        let staging = tempfile::tempdir_in(root)?;
        let env = staging.path().join("venv");
        let output = uv(root, hidden_env)
            .await?
            .args([
                "venv",
                "--no-project",
                "--managed-python",
                "--relocatable",
                "--python",
                VERSION,
            ])
            .arg(&env)
            .current_dir(root)
            .output()
            .await
            .context("Could not start uv")?;
        ensure!(
            output.status.success(),
            "Could not prepare Python {VERSION}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        if let Err(error) = fs::rename(env, runtime)
            && !executable.is_file()
        {
            return Err(error).context("Could not publish Python environment");
        }
    }
    Ok(executable)
}

async fn uv(root: &Path, hidden_env: Option<&str>) -> Result<Command> {
    let (target, checksum) = build()?;
    let runtime = root.join(format!("uv-{UV}-{target}"));
    let executable = runtime.join("uv");
    if !executable.is_file() {
        install(root.to_path_buf(), runtime, target, checksum).await?;
    }
    let mut command = Command::new(executable);
    if let Some(name) = hidden_env {
        command.env_remove(name);
    }
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"UV_") {
            command.env_remove(key);
        }
    }
    command
        .arg("--no-config")
        .env_remove(bare_proto::TOKEN_ENV)
        .env_remove("VIRTUAL_ENV")
        .env("UV_PYTHON_INSTALL_DIR", root.join("interpreters"))
        .env("UV_CACHE_DIR", root.join("cache/uv"))
        .env("UV_PYTHON_BIN_DIR", root.join("bin"))
        .kill_on_drop(true);
    Ok(command)
}

async fn install(parent: PathBuf, runtime: PathBuf, target: &str, checksum: &str) -> Result<()> {
    let name = format!("uv-{target}");
    let url = format!("{DOWNLOADS}/{UV}/{name}.tar.gz");
    let archive = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    ensure!(
        format!("{:x}", Sha256::digest(&archive)) == checksum,
        "uv archive did not match its pinned SHA-256 checksum"
    );

    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        tar::Archive::new(GzDecoder::new(archive.as_ref())).unpack(staging.path())?;

        let unpacked = staging.path().join(name);
        ensure!(
            unpacked.join("uv").is_file(),
            "uv archive is missing the executable"
        );

        // Publish the whole runtime at once. Another Bare process may have installed it first.
        match fs::rename(unpacked, &runtime) {
            Ok(()) => Ok(()),
            Err(_) if runtime.join("uv").is_file() => Ok(()),
            Err(error) => Err(error).context("Could not move uv into Bare's runtime directory"),
        }
    })
    .await?
}

fn build() -> Result<(&'static str, &'static str)> {
    let build = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-apple-darwin",
            "d905e1a64548255c3ed1235fc933e5f7d0d5b7351d2b458c715d47577fe1412c",
        ),
        ("macos", "x86_64") => (
            "x86_64-apple-darwin",
            "ed4e96c5b2c69dc1d3f0866ad5e3b659eeb6bd3e0f2dcf60b7c7d8fa39e77e72",
        ),
        ("linux", "aarch64") if cfg!(target_env = "gnu") => (
            "aarch64-unknown-linux-gnu",
            "33566e9a9736a658745e843cae59e9d749c46b370ec1a96394a1bbae4cfc64bc",
        ),
        ("linux", "x86_64") if cfg!(target_env = "gnu") => (
            "x86_64-unknown-linux-gnu",
            "0bc2e0afabc7791518b20545e54bc5dec8c401b4063ce4b5060133a73210f8ee",
        ),
        (os, arch) => bail!("Bare's Python runtime does not support this build ({os} {arch})"),
    };

    Ok(build)
}
