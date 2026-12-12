use crate::openai::PROVIDER;
use bare_proto::{Config, ModelSettings, SessionInfo};
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, ensure};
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
    let config: Config = bare_auth::read_json(&path)?;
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

fn model_settings(config: &Config, provider: &str, model: &str) -> ModelSettings {
    config
        .model_settings
        .get(&format!("{provider}/{model}"))
        .cloned()
        .unwrap_or_default()
}
#[must_use]
pub fn settings(info: &SessionInfo, config: &Config) -> ModelSettings {
    let mut settings = model_settings(config, PROVIDER, &info.model);
    if let Some(effort) = info.effort_overrides.get(&info.model) {
        settings.reasoning_effort = (effort != "auto").then(|| effort.clone());
    }
    settings
}
