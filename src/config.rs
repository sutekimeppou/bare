use crate::chat::SessionInfo;
use crate::mcp::McpServer;
use crate::provider::Provider;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::Path;
use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verbosity {
    Low,
    Medium,
    High,
}

#[derive(Clone, Default, Deserialize)]
pub struct ModelSettings {
    pub verbosity: Option<Verbosity>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_file: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub providers: Option<Vec<Provider>>,
    #[serde(default)]
    pub model_settings: BTreeMap<String, ModelSettings>,
    #[serde(default)]
    pub decision_models: DecisionModels,
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionModels {
    pub openai: Option<DecisionProvider>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionProvider {
    pub api_key_env: Option<String>,
    pub api_key_command: Option<Vec<String>>,
    pub models: Vec<String>,
}

pub fn read_system_prompt(settings: &ModelSettings, root: &Path) -> Result<String> {
    if let Some(file) = &settings.prompt_file {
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

pub fn load(root: &Path) -> Result<Config> {
    let path = root.join("config.json");
    if !path.exists() {
        return Ok(Config::default());
    }
    let config: Config = crate::storage::read_json(&path)?;
    for key in config.model_settings.keys() {
        ensure!(
            key.split_once('/').is_some_and(|(provider, model)| {
                !provider.is_empty() && !model.is_empty() && !model.starts_with('/')
            }) && !key.chars().any(char::is_whitespace),
            "Invalid model_settings key {key:?} in {}. Use <provider>/<model-id>, for example openai/gpt-6.2-sol.",
            path.display()
        );
    }

    if let Some(provider) = &config.decision_models.openai {
        match (&provider.api_key_env, &provider.api_key_command) {
            (Some(name), None) => ensure!(
                !name.is_empty()
                    && !name.contains(['=', '\0'])
                    && !name.chars().any(char::is_whitespace),
                "Invalid decision_models.openai.api_key_env in {}",
                path.display()
            ),
            (None, Some(command)) => ensure!(
                command
                    .first()
                    .is_some_and(|program| !program.trim().is_empty())
                    && !command.iter().any(|arg| arg.contains('\0')),
                "decision_models.openai.api_key_command must start with an executable name"
            ),
            _ => anyhow::bail!(
                "Set exactly one of api_key_env or api_key_command for decision_models.openai"
            ),
        }
        ensure!(
            !provider.models.is_empty(),
            "decision_models.openai.models must not be empty"
        );
        for model in &provider.models {
            ensure!(
                !model.is_empty()
                    && model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)),
                "Invalid decision_models.openai model ID {model:?}. Use an unqualified ID such as gpt-6-luna."
            );
        }
    }
    Ok(config)
}

fn model_settings(config: &Config, provider: &str, model: &str) -> ModelSettings {
    config
        .model_settings
        .get(&format!("{provider}/{model}"))
        .cloned()
        .unwrap_or_default()
}
#[must_use]
pub fn settings(info: &SessionInfo, config: &Config) -> ModelSettings {
    let (provider, model) = info
        .model
        .split_once('/')
        .unwrap_or(("openai", &info.model));
    let mut settings = model_settings(config, provider, model);
    if let Some(effort) = info.effort_overrides.get(&info.model) {
        settings.reasoning_effort = (effort != "auto").then(|| effort.clone());
    }
    settings
}
