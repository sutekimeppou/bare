use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::config::DecisionProvider;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, header::HeaderValue};

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::OnceCell;

pub(crate) struct Decisions {
    http: Client,
    pub config: DecisionProvider,
}

pub(crate) struct DecisionCalls<'a> {
    provider: &'a Decisions,
    authorization: OnceCell<Result<HeaderValue>>,
    completed: AtomicU64,
}

fn question(name: &str, q: &Value) -> Result<Value> {
    let instructions = q["instructions"]
        .as_str()
        .context("Expected question instructions")?;
    let criteria = &q["criteria"];
    let invalid = || format!("Invalid criteria for {name:?}");
    Ok(match q["type"].as_str() {
        Some("bool") => {
            let yes = criteria["true"].as_str().with_context(invalid)?;
            let no = criteria["false"].as_str().with_context(invalid)?;
            json!({"type":"predicate","name":name,"instructions":format!("{instructions}\n\nTrue means: {yes}\nFalse means: {no}")})
        }
        Some("choice") => {
            let entries = criteria.as_object().with_context(invalid)?;
            ensure!(entries.values().all(Value::is_string), "{}", invalid());
            let choices: Vec<_> = entries
                .iter()
                .map(|(value, description)| json!({"value":value,"description":description}))
                .collect();
            json!({"type":"choice","name":name,"instructions":instructions,"choices":choices})
        }
        Some("score") => {
            let labels = criteria.as_array().with_context(invalid)?;
            ensure!(labels.iter().all(Value::is_string), "{}", invalid());
            let levels: Vec<_> = labels.iter().map(|label| json!({"label":label})).collect();
            json!({"type":"score","name":name,"instructions":instructions,"levels":levels})
        }
        _ => bail!("Invalid type for question {name:?}"),
    })
}

impl Decisions {
    pub fn new(mut config: DecisionProvider) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()?;
        for model in &mut config.models {
            model.insert_str(0, "openai/");
        }
        Ok(Self { http, config })
    }

    pub fn instructions(&self) -> String {
        format!(
            "\n\nPython: `classify(model, state, questions)` sends a JSON state dict to a separately billed decision model ({}). Questions map IDs to dicts with `type`, `instructions` and `criteria`. Criteria: bool = {{'true': meaning, 'false': meaning}}, choice = {{label: meaning, ...}}, score = [level, ...] lowest first. Returns a dict with usage and answers keyed by ID: bool has probability of true, choice has choice, probabilities and confidence, score has zero-based score and confidence.",
            self.config.models.join(", ")
        )
    }

    pub fn calls(&self) -> DecisionCalls<'_> {
        DecisionCalls {
            provider: self,
            authorization: OnceCell::new(),
            completed: AtomicU64::new(0),
        }
    }

    async fn authorization(&self) -> Result<HeaderValue> {
        let key = if let Some(name) = &self.config.api_key_env {
            std::env::var(name)
                .ok()
                .filter(|key| !key.trim().is_empty())
                .with_context(|| format!("Set {name} for decision_models.openai"))?
        } else {
            let (program, args) = self
                .config
                .api_key_command
                .as_deref()
                .and_then(<[_]>::split_first)
                .context("Missing decision_models.openai.api_key_command")?;
            // Keep command output out of diagnostics, even on failure.
            let output = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .context("Could not run decision_models.openai.api_key_command")?;
            ensure!(
                output.status.success(),
                "decision_models.openai.api_key_command failed ({})",
                output.status
            );
            let key = std::str::from_utf8(&output.stdout)
                .context("api_key_command returned invalid UTF-8")?
                .trim();
            ensure!(!key.is_empty(), "api_key_command returned an empty key");
            key.to_owned()
        };
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .context("Invalid API key for decision_models.openai")?;
        authorization.set_sensitive(true);
        Ok(authorization)
    }
}

impl DecisionCalls<'_> {
    pub fn completed(self) -> u64 {
        self.completed.into_inner()
    }

    pub async fn classify(&self, request: Value) -> Result<Value> {
        let model = request["model"]
            .as_str()
            .context("Expected decision model")?;
        ensure!(
            self.provider.config.models.iter().any(|m| m == model),
            "Decision model {model:?} is not configured"
        );
        ensure!(request["state"].is_object(), "Expected state dict");
        let questions = request["questions"]
            .as_object()
            .context("Expected questions dict")?;
        let wire: Vec<_> = questions
            .iter()
            .map(|(name, q)| question(name, q))
            .collect::<Result<_>>()?;
        let body = json!({"model":model.trim_start_matches("openai/"),"input":request["state"].to_string(),"questions":wire});
        // Share failures too, so a declined unlock doesn't re-prompt for every item.
        let authorization = self
            .authorization
            .get_or_init(|| self.provider.authorization())
            .await
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        let response = self
            .provider
            .http
            .post("https://api.openai.com/v1/decisions")
            .header(reqwest::header::AUTHORIZATION, authorization.clone())
            .json(&body)
            .send()
            .await
            .context("OpenAI Decisions request failed")?;
        // Authentication errors can include part of the submitted key.
        ensure!(
            response.status().is_success(),
            "OpenAI Decisions returned {}",
            response.status()
        );
        let response: Value = response
            .json()
            .await
            .context("Invalid OpenAI Decisions response")?;
        let mut answers = Map::new();
        for answer in response["answers"]
            .as_array()
            .context("Missing decisions answers")?
        {
            let name = answer["name"].as_str().context("Missing answer name")?;
            let expected = questions
                .get(name)
                .with_context(|| format!("Unknown question {name:?}"))?;
            let value = answer_value(name, &expected["type"], answer)?;
            ensure!(
                answers.insert(name.to_owned(), value).is_none(),
                "Duplicate OpenAI Decisions answer"
            );
        }
        ensure!(
            answers.len() == questions.len(),
            "Incomplete OpenAI Decisions response"
        );
        self.completed.fetch_add(1, Ordering::Relaxed);
        Ok(json!({"model":model,"answers":answers,"usage":response["usage"]}))
    }
}

fn answer_value(name: &str, expected: &Value, answer: &Value) -> Result<Value> {
    let number = |key: &str| {
        answer[key]
            .as_number()
            .with_context(|| format!("Invalid {key} for {name:?}"))
    };
    Ok(match answer["type"].as_str() {
        Some("predicate") if expected == "bool" => {
            json!({"type":"bool","probability":number("probability")?})
        }
        Some("score") if expected == "score" => {
            json!({"type":"score","score":number("score")?,"confidence":number("confidence")?})
        }
        Some("choice") if expected == "choice" => {
            let choice = answer["choice"].as_str().context("Missing choice")?;
            let mut probabilities = Map::new();
            let values = answer["probabilities"]
                .as_array()
                .context("Missing probabilities")?;
            for p in values {
                let key = p["value"].as_str().context("Missing choice value")?;
                ensure!(p["probability"].is_number(), "Invalid probability");
                probabilities.insert(key.to_owned(), p["probability"].clone());
            }
            json!({"type":"choice","choice":choice,"confidence":number("confidence")?,"probabilities":probabilities})
        }
        Some("refusal") => bail!("OpenAI Decisions refused question {name:?}"),
        _ => bail!("Unexpected OpenAI Decisions answer for {name:?}"),
    })
}
