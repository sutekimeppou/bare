use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tokio::process::Command;

const VERSION: &str = "3.13.18";
const RELEASE: &str = "20261124";
const DOWNLOADS: &str =
    "https://releases.astral.sh/github/python-build-standalone/releases/download";

#[derive(Subcommand)]
pub enum Cli {
    /// Install packages for use in the Python tool.
    Add {
        #[arg(required = true)]
        packages: Vec<String>,
    },
}

pub async fn cli(root: &Path, command: Cli) -> Result<()> {
    let Cli::Add { packages } = command;
    let interpreter = interpreter(root).await?;
    let status = Command::new(interpreter)
        .args([
            "-I",
            "-m",
            "pip",
            "--isolated",
            "install",
            "--only-binary=:all:",
            "--",
        ])
        .env_remove(crate::program_resume::TOKEN_ENV)
        .env("PIP_CONFIG_FILE", "/dev/null")
        .args(packages)
        .status()
        .await
        .context("Could not start Bare's pip")?;

    ensure!(status.success(), "Bare's pip exited with {status}");
    Ok(())
}

pub(super) async fn interpreter(root: &Path) -> Result<PathBuf> {
    let (target, checksum) = build()?;
    let parent = root.join("python");
    let runtime = parent.join(format!("{VERSION}-{RELEASE}-{target}"));
    let executable = runtime.join("bin/python3");
    if !executable.is_file() {
        install(parent, runtime, target, checksum)
            .await
            .with_context(|| format!("Could not set up Bare's Python {VERSION}"))?;
    }

    Ok(executable)
}

async fn install(parent: PathBuf, runtime: PathBuf, target: &str, checksum: &str) -> Result<()> {
    let url = format!(
        "{DOWNLOADS}/{RELEASE}/cpython-{VERSION}%2B{RELEASE}-{target}-install_only_stripped.tar.gz"
    );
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
        "Python archive did not match its pinned SHA-256 checksum"
    );

    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&parent)?;
        let staging = tempfile::tempdir_in(parent)?;
        tar::Archive::new(GzDecoder::new(archive.as_ref())).unpack(staging.path())?;

        let unpacked = staging.path().join("python");
        ensure!(
            unpacked.join("bin/python3").is_file(),
            "Python archive is missing its interpreter"
        );

        // Publish the whole runtime at once. Another Bare process may have installed it first.
        match fs::rename(unpacked, &runtime) {
            Ok(()) => Ok(()),
            Err(_) if runtime.join("bin/python3").is_file() => Ok(()),
            Err(error) => Err(error).context("Could not move Python into Bare's runtime directory"),
        }
    })
    .await?
}

fn build() -> Result<(&'static str, &'static str)> {
    let build = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-apple-darwin",
            "296f0903cccda15a5c9d3d8393cd2204718aeffd9b095a00f812d75c7b1c0967",
        ),
        ("macos", "x86_64") => (
            "x86_64-apple-darwin",
            "bb16e167ec9e38368118ce3e43ba2c7852fea2cdba16e1852555a8997747f78a",
        ),
        ("linux", "aarch64") if cfg!(target_env = "gnu") => (
            "aarch64-unknown-linux-gnu",
            "300d388cef58ff23f101e1a41512dc51db9adae136b138c61af9ae1b1d9703a7",
        ),
        ("linux", "x86_64") if cfg!(target_env = "gnu") => (
            "x86_64-unknown-linux-gnu",
            "b56ceb4fc1d8f0c49b7bd4dc91cd176bad7b86a88b9fc509bae6b10b3ee36692",
        ),
        (os, arch) => bail!("Bare's Python runtime does not support this build ({os} {arch})"),
    };

    Ok(build)
}
