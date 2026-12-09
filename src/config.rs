use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::Deserialize;

#[derive(Clone, Default, Deserialize)]
pub struct ModelSettings {
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_file: Option<PathBuf>,
}

impl ModelSettings {
    pub fn read_system_prompt(&self, root: &Path) -> Result<String> {
        if let Some(file) = &self.prompt_file {
            let path = root.join(file);
            return std::fs::read_to_string(&path)
                .with_context(|| format!("Could not read model prompt {}", path.display()));
        }

        let path = root.join("PROMPT.md");
        match std::fs::read_to_string(&path) {
            Ok(prompt) => Ok(prompt),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Ok(include_str!("PROMPT.md").to_owned())
            }
            Err(error) => Err(error)
                .with_context(|| format!("Could not read global system prompt {}", path.display())),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub model_settings: BTreeMap<String, ModelSettings>,
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join("config.json");
        if !path.exists() {
            return Ok(Self::default());
        }
        let config: Self = crate::session::read_json(&path)?;
        for key in config.model_settings.keys() {
            ensure!(
                key.split_once('/').is_some_and(|(provider, model)| {
                    !provider.is_empty() && !model.is_empty() && !model.starts_with('/')
                }) && !key.chars().any(char::is_whitespace),
                "Invalid model_settings key {key:?} in {}. Use <provider>/<model-id>, for example openai/gpt-6.2-sol.",
                path.display()
            );
        }

        Ok(config)
    }

    pub fn model_settings(&self, provider: &str, model: &str) -> ModelSettings {
        self.model_settings
            .get(&format!("{provider}/{model}"))
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Clone, Deserialize)]
pub struct McpServer {
    #[serde(rename = "type")]
    pub transport: Option<String>,
    pub url: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub oauth: Option<McpOAuth>,
    pub timeout: Option<u64>,
    pub enabled: Option<bool>,
    pub description: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuth {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub callback_url: Option<String>,
    pub client_name: Option<String>,
    pub client_metadata_url: Option<String>,
    pub scope: Option<String>,
}

impl McpServer {
    pub fn validate(&self) -> Result<()> {
        match (
            self.command.as_deref(),
            self.url.as_deref(),
            self.transport.as_deref(),
        ) {
            (Some(command), None, None | Some("stdio")) if !command.is_empty() => {
                ensure!(
                    self.headers.is_empty() && self.oauth.is_none(),
                    "Stdio MCP servers cannot have headers or OAuth settings"
                );
            }
            (None, Some(url), None | Some("http" | "streamable-http")) => {
                let url = Url::parse(url).context("Invalid MCP URL")?;
                ensure!(
                    url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url)),
                    "MCP URL must use HTTPS unless it points to loopback"
                );
                ensure!(
                    url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none(),
                    "MCP URL cannot contain credentials or a fragment"
                );
            }
            _ => anyhow::bail!("Set either command for stdio or url for streamable HTTP"),
        }
        ensure!(
            self.timeout != Some(0),
            "MCP timeout must be at least one second"
        );
        Ok(())
    }

    pub fn has_authorization_header(&self) -> bool {
        self.headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
    }
}

pub fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

pub fn expand_env(mut value: &str) -> Result<String> {
    let mut expanded = String::new();
    while let Some((before, variable)) = value.split_once("${") {
        let (variable, rest) = variable
            .split_once('}')
            .context("Unclosed environment variable reference")?;
        expanded.push_str(before);
        expanded.push_str(
            &std::env::var(variable)
                .with_context(|| format!("Set the {variable} environment variable"))?,
        );
        value = rest;
    }
    expanded.push_str(value);
    Ok(expanded)
}
