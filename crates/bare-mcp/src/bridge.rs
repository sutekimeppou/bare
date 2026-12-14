use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rmcp::model::CallToolRequestParams;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::Mcp;

#[derive(Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Request {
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

pub async fn dispatch(
    request: Request,
    mcp: &Mutex<Mcp>,
    calls: &std::sync::Mutex<&mut BTreeMap<String, usize>>,
) -> Result<Value> {
    match request {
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
