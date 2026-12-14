use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bare_proto::DecisionProvider;
use reqwest::{Client, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::OnceCell;

pub(crate) struct Decisions {
    http: Client,
    key_command: Option<Vec<String>>,
    pub key_env: Option<String>,
    models: Vec<String>,
}

pub(crate) struct DecisionCalls<'a> {
    provider: &'a Decisions,
    authorization: OnceCell<Result<HeaderValue>>,
    completed: AtomicU64,
}

#[derive(Deserialize)]
pub(crate) struct Request {
    model: String,
    state: Map<String, Value>,
    questions: BTreeMap<String, Question>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Question {
    Bool {
        instructions: String,
        criteria: Meanings,
    },
    Choice {
        instructions: String,
        criteria: BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

#[derive(Deserialize)]
struct Meanings {
    #[serde(rename = "true")]
    positive: String,
    #[serde(rename = "false")]
    negative: String,
}

impl Question {
    fn wire(&self, name: &str) -> Result<Value> {
        Ok(match self {
            Self::Bool {
                instructions,
                criteria,
            } => json!({
                "type": "predicate", "name": name,
                "instructions": format!("{instructions}\n\nTrue means: {}\nFalse means: {}", criteria.positive, criteria.negative),
            }),
            Self::Choice {
                instructions,
                criteria,
            } => {
                ensure!(
                    (2..=255).contains(&criteria.len()),
                    "Question {name:?} needs 2 to 255 choices"
                );
                let choices: Vec<_> = criteria
                    .iter()
                    .map(|(value, description)| json!({"value":value, "description":description}))
                    .collect();
                json!({"type":"choice", "name":name, "instructions":instructions, "choices":choices})
            }
            Self::Score {
                instructions,
                criteria,
            } => {
                ensure!(
                    (2..=10).contains(&criteria.len()),
                    "Question {name:?} needs 2 to 10 score levels"
                );
                let levels: Vec<_> = criteria
                    .iter()
                    .map(|label| json!({"label":label}))
                    .collect();
                json!({"type":"score", "name":name, "instructions":instructions, "levels":levels})
            }
        })
    }
}

#[derive(Deserialize)]
struct Response {
    answers: Vec<Answer>,
    usage: Value,
}

#[derive(Deserialize)]
struct Answer {
    name: String,
    #[serde(flatten)]
    value: AnswerValue,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnswerValue {
    Predicate {
        probability: f64,
    },
    Choice {
        choice: String,
        confidence: f64,
        probabilities: Vec<Probability>,
    },
    Score {
        score: f64,
        confidence: f64,
    },
    Refusal,
}

#[derive(Deserialize)]
struct Probability {
    value: String,
    probability: f64,
}

impl Decisions {
    pub fn new(config: DecisionProvider) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            key_command: config.api_key_command,
            key_env: config.api_key_env,
            models: config
                .models
                .into_iter()
                .map(|id| format!("openai/{id}"))
                .collect(),
        })
    }

    pub fn instructions(&self) -> String {
        format!(
            "\n\nPython: `classify(model, state, questions)` sends a JSON state dict to a separately billed decision model ({}). Questions map IDs to dicts with `type`, `instructions` and `criteria`. Criteria: bool = {{'true': meaning, 'false': meaning}}, choice = {{label: meaning, ...}}, score = [level, ...] lowest first. Returns a dict with usage and answers keyed by ID: bool has probability of true, choice has choice, probabilities and confidence, score has zero-based score and confidence.",
            self.models.join(", ")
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
        let key = if let Some(name) = &self.key_env {
            std::env::var(name)
                .ok()
                .filter(|key| !key.trim().is_empty())
                .with_context(|| format!("Set {name} for decision_models.openai"))?
        } else {
            let (program, args) = self
                .key_command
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

    pub async fn classify(&self, request: Request) -> Result<Value> {
        ensure!(
            self.provider.models.contains(&request.model),
            "Decision model {:?} is not configured",
            request.model
        );
        let model = request.model.trim_start_matches("openai/");
        ensure!(
            (1..=400).contains(&request.questions.len()),
            "Provide 1 to 400 questions"
        );
        let questions: Vec<_> = request
            .questions
            .iter()
            .map(|(name, q)| q.wire(name))
            .collect::<Result<_>>()?;
        let body = json!({
            "model": model,
            "input": serde_json::to_string(&request.state)?,
            "questions": questions,
        });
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
        let response: Response = response
            .json()
            .await
            .context("Invalid OpenAI Decisions response")?;
        let result = response.result(&request)?;
        self.completed.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }
}

impl Response {
    fn result(self, request: &Request) -> Result<Value> {
        let mut answers = Map::new();
        ensure!(
            self.answers.len() == request.questions.len(),
            "Incomplete OpenAI Decisions response"
        );
        for Answer { name, value } in self.answers {
            let answer = match (request.questions.get(&name), value) {
                (Some(Question::Bool { .. }), AnswerValue::Predicate { probability }) => {
                    json!({"type":"bool", "probability":probability})
                }
                (
                    Some(Question::Choice { .. }),
                    AnswerValue::Choice {
                        choice,
                        confidence,
                        probabilities,
                    },
                ) => {
                    let probabilities: BTreeMap<_, _> = probabilities
                        .into_iter()
                        .map(|p| (p.value, p.probability))
                        .collect();
                    json!({"type":"choice", "choice":choice, "confidence":confidence, "probabilities":probabilities})
                }
                (Some(Question::Score { .. }), AnswerValue::Score { score, confidence }) => {
                    json!({"type":"score", "score":score, "confidence":confidence})
                }
                (_, AnswerValue::Refusal) => bail!("OpenAI Decisions refused question {name:?}"),
                _ => bail!("Unexpected OpenAI Decisions answer for {name:?}"),
            };
            ensure!(
                answers.insert(name, answer).is_none(),
                "Duplicate OpenAI Decisions answer"
            );
        }
        Ok(json!({"model":request.model, "answers":answers, "usage":self.usage}))
    }
}
