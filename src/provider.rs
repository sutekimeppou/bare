use crate::{
    app::Event,
    chat::{Model, SessionInfo, Usage},
    claude::Claude,
    config::{Config, ModelSettings},
    openai::{self, OpenAi},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Instant};

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenAi,
    Claude,
}

#[derive(Debug)]
pub struct RejectedTranscript;

impl std::fmt::Display for RejectedTranscript {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Invalid transcript")
    }
}

impl std::error::Error for RejectedTranscript {}

pub struct Response {
    pub final_started: Option<Instant>,
    pub items: Vec<Value>,
    pub usage: Option<Usage>,
    pub tier: Option<String>,
}

pub struct Providers {
    openai: Option<OpenAi>,
    claude: Option<Claude>,
    claude_first: bool,
}

impl Providers {
    pub fn new(root: &Path, config: &Config) -> Result<Self> {
        let enabled = config.providers.as_deref().unwrap_or(&[Provider::OpenAi]);
        ensure!(!enabled.is_empty(), "Enable at least one provider");
        let claude = enabled.contains(&Provider::Claude).then(Claude::default);
        let mut openai = enabled
            .contains(&Provider::OpenAi)
            .then(|| OpenAi::new(root))
            .transpose()?;
        if let Some(provider) = &openai
            && let Err(error) = provider.auth.check()
        {
            if claude.is_none() {
                return Err(error);
            }
            openai = None;
        }
        Ok(Self {
            openai,
            claude,
            claude_first: enabled.first() == Some(&Provider::Claude),
        })
    }

    pub fn cached_models(&self) -> (Vec<Model>, bool) {
        let (models, fresh) = self.openai.as_ref().map_or_default(OpenAi::cached_models);
        (models, fresh && self.claude.is_none())
    }

    pub fn default_model(&self, models: &[Model]) -> String {
        if self.claude_first || self.openai.is_none() {
            "claude/default".into()
        } else {
            openai::default_model(models)
        }
    }

    pub async fn models(&self, cwd: &Path) -> Result<Vec<Model>> {
        let openai = async {
            match self.openai.as_ref() {
                Some(p) => p.models().await,
                None => Ok(Vec::new()),
            }
        };
        let claude = async {
            match &self.claude {
                Some(p) => p.models(cwd).await,
                None => Ok(Vec::new()),
            }
        };
        let (openai, claude) = tokio::join!(openai, claude);
        let ordered = if self.claude_first {
            (claude, openai)
        } else {
            (openai, claude)
        };
        match ordered {
            (Ok(mut first), Ok(second)) => {
                first.extend(second);
                Ok(first)
            }
            (Err(_), Ok(m)) | (Ok(m), Err(_)) if !m.is_empty() => Ok(m),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    }

    pub fn context_window(&self, model: &str) -> Option<u64> {
        if model.starts_with("claude/") {
            self.claude.as_ref()?.context_window(model)
        } else {
            self.openai.as_ref()?.context_window(model)
        }
    }

    pub async fn respond(
        &self,
        session: &SessionInfo,
        settings: &ModelSettings,
        prompt: &str,
        items: &[Value],
        first_token: &mut Option<Instant>,
        delta: impl FnMut(Event),
    ) -> Result<Response> {
        if session.model.starts_with("claude/") {
            let claude = self
                .claude
                .as_ref()
                .context("The selected provider is not enabled")?;
            return Box::pin(claude.respond(session, settings, prompt, items, first_token, delta))
                .await;
        }
        ensure!(
            !session.model.contains('/'),
            "Unknown model: {}",
            session.model
        );
        self.openai
            .as_ref()
            .context("OpenAI is not enabled")?
            .respond(session, settings, prompt, items, first_token, delta)
            .await
    }
}

pub fn tools() -> [Value; 2] {
    [
        json!({
            "type": "function",
            "name": "python",
            "description": format!("Run Python in a fresh process, in the foreground by default. `background: true` starts it in the background and wakes you automatically when it finishes. Scripts support top-level `await` and can use `asyncio` to run tasks concurrently within a single tool call. `bash(command, cwd=None)` returns shell output in `.stdout`. Python helpers such as `bash` and `mcp.call` are synchronous; use `asyncio.to_thread` to run blocking helpers concurrently. Attach images with `image(path)`. `prelude` is a private `pathlib.Path` to session Python source (64 KiB UTF-8) run before each call in the same globals. Startup errors print a traceback but the call still runs. `store(key, value)` and `load(key)` keep JSON values across calls in this session. Limits in UTF-8 bytes: {} per serialized value, {} total including keys. Delete with `store(key, None)`. To install a third-party package, run `bare python add <package>`.", crate::runtime::STORE_VALUE_LIMIT, crate::runtime::STORE_TOTAL_LIMIT),
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {"type": "string"},
                    "background": {"type": "boolean", "default": false}
                },
                "required": ["code"],
                "additionalProperties": false
            }
        }),
        json!({
            "type": "function",
            "name": "wait",
            "description": "Wait for a background execution and collect its remaining output. Set `terminate: true` to stop it and its subprocesses.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {"type": "integer"},
                    "terminate": {"type": "boolean"}
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
    ]
}
