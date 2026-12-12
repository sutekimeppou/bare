use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use rmcp::model::CallToolRequestParams;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::Mcp;

const MAX_PEERS: usize = 8;
const MAX_REQUEST: usize = 256 * 1024;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
enum Request {
    Servers,
    Tools {
        server: String,
        query: Option<String>,
    },
    Skills {
        server: String,
    },
    Skill {
        server: String,
        skill: String,
    },
    Read {
        server: String,
        uri: String,
    },
    Describe {
        server: String,
        tool: String,
    },
    Call {
        server: String,
        tool: String,
        arguments: Map<String, Value>,
    },
}

pub struct Bridge {
    _directory: TempDir,
    path: PathBuf,
    listener: UnixListener,
}

impl Bridge {
    pub fn bind() -> Result<Self> {
        // Unix socket paths are limited to 104 bytes on macOS. TMPDIR can already be long.
        let directory = tempfile::Builder::new()
            .prefix("bare-mcp-")
            .tempdir_in("/tmp")?;
        let path = directory.path().join("rpc");
        let listener = UnixListener::bind(&path).context("Could not open the Python MCP socket")?;
        Ok(Self {
            _directory: directory,
            path,
            listener,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn serve(&self, mcp: &mut Mcp, calls: &mut BTreeMap<String, usize>) -> Result<()> {
        let mcp = Mutex::new(mcp);
        let calls = std::sync::Mutex::new(calls);
        let mut peers = FuturesUnordered::new();
        loop {
            tokio::select! {
                incoming = self.listener.accept(), if peers.len() < MAX_PEERS => {
                    let (peer, _) = incoming?;
                    peers.push(serve_peer(peer, &mcp, &calls));
                }
                _ = peers.next(), if !peers.is_empty() => {}
            }
        }
    }
}

async fn serve_peer(
    mut peer: UnixStream,
    mcp: &Mutex<&mut Mcp>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) {
    let response = match dispatch(&mut peer, mcp, calls).await {
        Ok(value) => json!({"result": value}),
        Err(error) => json!({"error": format!("{error:#}")}),
    };
    let Ok(mut response) = serde_json::to_vec(&response) else {
        return;
    };
    if response.len() > MAX_RESPONSE {
        response = br#"{"error":"MCP result exceeded 8 MiB"}"#.to_vec();
    }
    if peer
        .write_u32(u32::try_from(response.len()).expect("bounded MCP response"))
        .await
        .is_ok()
    {
        let _ = peer.write_all(&response).await;
    }
}

async fn dispatch(
    peer: &mut UnixStream,
    mcp: &Mutex<&mut Mcp>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) -> Result<Value> {
    let size = peer.read_u32().await? as usize;
    ensure!(size <= MAX_REQUEST, "MCP request exceeded 256 KiB");
    let mut buffer = vec![0; size];
    peer.read_exact(&mut buffer).await?;
    match serde_json::from_slice(&buffer)? {
        Request::Servers => Ok(mcp.lock().await.describe_servers()),
        Request::Tools { server, query } => {
            let tools = mcp.lock().await.tools(&server).await?;
            let query = query.as_deref().unwrap_or_default().to_lowercase();
            let summaries: Vec<_> = tools
                .iter()
                .filter_map(|tool| {
                    let description = tool.description.as_deref().unwrap_or_default();
                    if !tool.name.to_lowercase().contains(&query)
                        && !description.to_lowercase().contains(&query)
                    {
                        return None;
                    }
                    let brief: String = description
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(180)
                        .collect();
                    Some(json!({"name": tool.name, "description": brief}))
                })
                .collect();
            Ok(json!(summaries))
        }
        Request::Skills { server } => {
            let client = mcp.lock().await.client(&server).await?;
            let entries = client.list_skills().await?;
            let summaries = entries
                .iter()
                .map(|entry| {
                    json!({
                        "server": server,
                        "uri": entry.uri,
                        "name": entry.name(),
                        "description": entry.frontmatter.description,
                    })
                })
                .collect();
            Ok(Value::Array(summaries))
        }
        Request::Skill { server, skill } => {
            let client = mcp.lock().await.client(&server).await?;
            client.load_skill(&server, &skill).await
        }
        Request::Read { server, uri } => {
            let client = mcp.lock().await.client(&server).await?;
            client.read_skill_file(&server, &uri).await
        }
        Request::Describe { server, tool } => {
            let tools = mcp.lock().await.tools(&server).await?;
            let description = tools
                .iter()
                .find(|candidate| candidate.name == tool)
                .with_context(|| format!("MCP server {server} has no tool named {tool}"))?;
            Ok(
                json!({"name": description.name, "description": description.description, "inputSchema": description.input_schema}),
            )
        }
        Request::Call {
            server,
            tool,
            arguments,
        } => {
            let client = mcp.lock().await.client(&server).await?;
            *calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(server.clone())
                .or_default() += 1;

            // A timed-out invocation may already have run. Don't retry it.
            let request = CallToolRequestParams::new(tool).with_arguments(arguments);
            let result = timeout(client.limit, client.peer.call_tool(request))
                .await
                .with_context(|| format!("MCP call to {server} timed out"))?
                .with_context(|| format!("MCP call to {server} failed"))?;
            Ok(serde_json::to_value(result)?)
        }
    }
}
