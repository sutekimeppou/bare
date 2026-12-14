use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use bare_mcp::Mcp;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

use crate::decisions::{DecisionCalls, Decisions};

const MAX_PEERS: usize = 8;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

pub struct Bridge {
    _directory: TempDir,
    path: PathBuf,
    listener: UnixListener,
}

impl Bridge {
    pub fn bind() -> Result<Self> {
        // Unix socket paths are limited to 104 bytes on macOS. TMPDIR can already be long.
        let directory = tempfile::Builder::new()
            .prefix("bare-rpc-")
            .tempdir_in("/tmp")?;
        let path = directory.path().join("rpc");
        let listener = UnixListener::bind(&path).context("Could not open the Python socket")?;
        Ok(Self {
            _directory: directory,
            path,
            listener,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn serve(
        &self,
        mcp: &Mutex<Mcp>,
        decisions: Option<&Decisions>,
        calls: &mut BTreeMap<String, usize>,
    ) -> Result<()> {
        let decisions = decisions.map(Decisions::calls);
        let calls = std::sync::Mutex::new(calls);
        let mut peers = FuturesUnordered::new();
        loop {
            tokio::select! {
                incoming = self.listener.accept(), if peers.len() < MAX_PEERS => {
                    let (peer, _) = incoming?;
                    peers.push(serve_peer(peer, mcp, decisions.as_ref(), &calls));
                }
                _ = peers.next(), if !peers.is_empty() => {}
            }
        }
    }
}

async fn serve_peer(
    mut peer: UnixStream,
    mcp: &Mutex<Mcp>,
    decisions: Option<&DecisionCalls<'_>>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) {
    let response = match dispatch(&mut peer, mcp, decisions, calls).await {
        Ok(value) => json!({"result": value}),
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    let Ok(mut response) = serde_json::to_vec(&response) else {
        return;
    };
    if response.len() > MAX_RESPONSE {
        response = br#"{"error":"Python bridge result exceeded 8 MiB"}"#.to_vec();
    }
    if peer
        .write_u32(u32::try_from(response.len()).expect("bounded bridge response"))
        .await
        .is_ok()
    {
        let _ = peer.write_all(&response).await;
    }
}

async fn dispatch(
    peer: &mut UnixStream,
    mcp: &Mutex<Mcp>,
    decisions: Option<&DecisionCalls<'_>>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) -> Result<Value> {
    let kind = peer.read_u8().await?;
    let size = peer.read_u32().await? as usize;
    match kind {
        b'M' => ensure!(size <= 256 * 1024, "MCP request exceeded 256 KiB"),
        b'D' => ensure!(size <= 16 * 1024 * 1024, "Decision request exceeded 16 MiB"),
        _ => anyhow::bail!("Unknown Python bridge request"),
    }
    let mut buffer = vec![0; size];
    peer.read_exact(&mut buffer).await?;
    if kind == b'D' {
        return decisions
            .context("No decision models configured")?
            .classify(serde_json::from_slice(&buffer)?)
            .await;
    }
    bare_mcp::dispatch(serde_json::from_slice(&buffer)?, mcp, calls).await
}
