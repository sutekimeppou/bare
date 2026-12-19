use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::mcp::Mcp;
use crate::runtime::ToolResult;
use anyhow::{Context, Result, ensure};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::decisions::DecisionCalls;

const MAX_PEERS: usize = 8;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

pub struct Wait {
    pub id: u64,
    pub terminate: bool,
    pub reply: oneshot::Sender<ToolResult>,
}

pub struct Bridge {
    caller: u64,
    waits: mpsc::UnboundedSender<Wait>,
    images: std::sync::Mutex<Vec<String>>,
    _directory: TempDir,
    path: PathBuf,
    listener: UnixListener,
}

impl Bridge {
    pub fn bind(caller: u64, waits: mpsc::UnboundedSender<Wait>) -> Result<Self> {
        // Unix socket paths are limited to 104 bytes on macOS. TMPDIR can already be long.
        let directory = tempfile::Builder::new()
            .prefix("bare-rpc-")
            .tempdir_in("/tmp")?;
        let path = directory.path().join("rpc");
        let listener = UnixListener::bind(&path).context("Could not open the Python socket")?;
        Ok(Self {
            caller,
            waits,
            images: std::sync::Mutex::default(),
            _directory: directory,
            path,
            listener,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn take_images(&self) -> Vec<String> {
        std::mem::take(&mut *crate::recover(self.images.lock()))
    }

    async fn wait(&self, buffer: &[u8]) -> Result<Value> {
        #[derive(serde::Deserialize)]
        struct Request {
            id: u64,
            terminate: bool,
        }
        let Request { id, terminate } = serde_json::from_slice(buffer)?;
        // Waiting only on earlier executions rules out self-waits and cycles.
        ensure!(id < self.caller, "Can only wait on earlier executions");
        let (reply, rx) = oneshot::channel();
        self.waits
            .send(Wait {
                id,
                terminate,
                reply,
            })
            .context("Python job manager stopped")?;
        let result = rx
            .await
            .with_context(|| format!("Unknown or already collected execution #{id}"))?;
        crate::recover(self.images.lock()).extend(result.images);
        Ok(Value::String(result.detail))
    }

    pub async fn serve(
        &self,
        mcp: &Mutex<Mcp>,
        decisions: Option<&DecisionCalls<'_>>,
        calls: &mut BTreeMap<String, usize>,
    ) -> Result<()> {
        let calls = std::sync::Mutex::new(calls);
        let mut peers = FuturesUnordered::new();
        loop {
            tokio::select! {
                incoming = self.listener.accept(), if peers.len() < MAX_PEERS => {
                    let (peer, _) = incoming?;
                    peers.push(serve_peer(self, peer, mcp, decisions, &calls));
                }
                _ = peers.next(), if !peers.is_empty() => {}
            }
        }
    }
}

async fn serve_peer(
    bridge: &Bridge,
    mut peer: UnixStream,
    mcp: &Mutex<Mcp>,
    decisions: Option<&DecisionCalls<'_>>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) {
    let response = match dispatch(bridge, &mut peer, mcp, decisions, calls).await {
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
    bridge: &Bridge,
    peer: &mut UnixStream,
    mcp: &Mutex<Mcp>,
    decisions: Option<&DecisionCalls<'_>>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) -> Result<Value> {
    let kind = peer.read_u8().await?;
    let size = peer.read_u32().await? as usize;
    match kind {
        b'W' => ensure!(size <= 128, "Invalid wait request"),
        b'M' => ensure!(size <= 256 * 1024, "MCP request exceeded 256 KiB"),
        b'D' => ensure!(size <= 16 * 1024 * 1024, "Decision request exceeded 16 MiB"),
        _ => anyhow::bail!("Unknown Python bridge request"),
    }
    let mut buffer = vec![0; size];
    peer.read_exact(&mut buffer).await?;
    if kind == b'W' {
        return bridge.wait(&buffer).await;
    }
    if kind == b'D' {
        return decisions
            .context("No decision models configured")?
            .classify(serde_json::from_slice(&buffer)?)
            .await;
    }
    crate::mcp::dispatch(serde_json::from_slice(&buffer)?, mcp, calls).await
}
