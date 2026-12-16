use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use eventsource_stream::{EventStreamError, Eventsource as _};
use futures_util::StreamExt as _;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap as _};
use serde_json::{Value, json};

use bare_auth::{Auth, read_json, write_json};
use bare_proto::{MessagePhase, Model, ModelSettings, PROMPT_ID, SessionInfo, Usage};
pub const PROVIDER: &str = "openai";
const DEFAULT_MODEL: &str = "gpt-6.2-sol";

const API: &str = "https://api.openai.com/v1";
const CATALOG_MAX_AGE: Duration = Duration::from_hours(1);

pub enum ResponseDelta {
    ReasoningStarted,
    ReasoningFinished,
    MessageStarted(Option<MessagePhase>),
    Text(String),
    GeneratingTool,
}

pub struct OpenAi {
    client: Client,
    catalog_path: PathBuf,
    context_windows: RwLock<HashMap<String, u64>>,
    pub auth: Auth,
}

#[must_use]
pub fn default_model(models: &[Model]) -> String {
    models
        .first()
        .map_or(DEFAULT_MODEL, |model| model.slug.as_str())
        .to_owned()
}

pub struct Response {
    pub final_started: Option<Instant>,
    pub items: Vec<Value>,
    pub usage: Option<Usage>,
    pub tier: Option<String>,
}

#[derive(Debug)]
pub struct RejectedTranscript;

impl std::fmt::Display for RejectedTranscript {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Responses rejected the request")
    }
}

impl std::error::Error for RejectedTranscript {}

#[derive(Debug)]
pub struct InterruptedStream;

impl std::fmt::Display for InterruptedStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The OpenAI stream ended before the response completed")
    }
}

impl std::error::Error for InterruptedStream {}

impl OpenAi {
    pub fn new(root: &Path) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(120))
            .build()?;
        let auth = Auth::new(root)?;
        let catalog_path = root.join("models.json");
        Ok(Self {
            client,
            catalog_path,
            context_windows: RwLock::default(),
            auth,
        })
    }

    pub async fn login(&self) -> Result<()> {
        self.auth.login().await?;
        let _ = std::fs::remove_file(&self.catalog_path);
        Ok(())
    }

    fn update_context_windows(&self, models: &[Model]) {
        let windows = models
            .iter()
            .filter_map(|model| {
                let limit = model.context_window.filter(|limit| *limit > 0)?;
                Some((model.slug.clone(), limit))
            })
            .collect();
        *self
            .context_windows
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = windows;
    }

    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.context_windows
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(model)
            .copied()
    }

    pub fn cached_models(&self) -> (Vec<Model>, bool) {
        let models = read_json::<Vec<Model>>(&self.catalog_path).unwrap_or_default();
        let fresh = !models.is_empty()
            && self
                .catalog_path
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < CATALOG_MAX_AGE);
        self.update_context_windows(&models);
        (models, fresh)
    }

    pub async fn models(&self) -> Result<Vec<Model>> {
        #[derive(Deserialize)]
        struct Catalog {
            #[serde(alias = "data")]
            models: Vec<Model>,
        }

        let token = self.auth.access_token().await?;
        let mut delays = [2, 4, 8].into_iter();
        let response = loop {
            let response = self
                .client
                .get(format!("{API}/models"))
                .bearer_auth(&token)
                .send()
                .await?;
            if retryable(response.status())
                && let Some(seconds) = delays.next()
            {
                drop(response);
                tokio::time::sleep(Duration::from_secs(seconds)).await;
            } else {
                break response;
            }
        };
        let catalog: Catalog = check_status(response).await?.json().await?;
        let models: Vec<_> = catalog
            .models
            .into_iter()
            .filter(|model| {
                model
                    .visibility
                    .as_deref()
                    .is_none_or(|visibility| visibility == "list")
            })
            .collect();
        self.update_context_windows(&models);
        let _ = write_json(&self.catalog_path, &models);
        Ok(models)
    }

    async fn send(
        &self,
        session: &SessionInfo,
        settings: &ModelSettings,
        prompt: &str,
        items: &[Value],
    ) -> Result<reqwest::Response> {
        let token = self.auth.access_token().await?;
        // GPT-6.2+ bills top-level instructions as uncached input. Keep this
        // prefix on the wire, outside the editable conversation.
        let instructions = json!({"role": "developer", "content": prompt});
        let input = std::iter::once(&instructions)
            .chain(items)
            .filter(|item| item["type"] != "reasoning" || item["encrypted_content"].is_string())
            .map(InputItem)
            .collect();
        let id = session.id;
        let mut request = json!({
            "model": session.model,
            "store": false,
            "stream": true,
            "parallel_tool_calls": false,
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": id,
            "tools": [{
                "type": "namespace",
                "name": "bare",
                "description": "Run code in the local workspace.",
                "tools": [{
                    "type": "function",
                    "name": "python",
                    "description": "Run Python in a fresh process. Scripts support top-level `await` and can use `asyncio` to run tasks concurrently within a single tool call. `bash(command)` returns shell output in `.stdout`. Python helpers such as `bash` and `mcp.call` are synchronous; use `asyncio.to_thread` to run blocking helpers concurrently. Attach images with `image(path)`. `store(key, value)` and `load(key)` keep JSON values across Python calls in this session. Import standard-library modules directly. To install a third-party package, run `bare python add <package>`. The optional yield_time_ms defaults to 30000; use 0 to background immediately. Call yield_control() to return output so far and keep running. User steering can also yield execution. Use wait with the returned ID to collect more output. Up to 8 executions can run concurrently; the last 16 uncollected results are available until switching chats, forking, rewinding or quitting. Store changes merge by key on successful completion; concurrent writes to the same key use the last completion.",
                    "strict": false,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "code": {"type": "string"},
                            "yield_time_ms": {"type": "integer", "minimum": 0}
                        },
                        "required": ["code"],
                        "additionalProperties": false
                    }
                }, {
                    "type": "function",
                    "name": "wait",
                    "description": "Wait for a background Python execution. Returns only new output and closes the ID on completion. Default yield_time_ms is 10000; 0 polls. Set terminate to true to stop the execution and its subprocesses.",
                    "strict": false,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "integer"},
                            "yield_time_ms": {"type": "integer", "minimum": 0},
                            "terminate": {"type": "boolean"}
                        },
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }]
            }],
        });

        if let Some(verbosity) = settings.verbosity {
            request["text"] = json!({"verbosity": verbosity});
        }
        if let Some(effort) = &settings.reasoning_effort {
            request["reasoning"] = json!({"effort": effort});
        }
        if let Some(tier) = &settings.service_tier {
            request["service_tier"] = json!(tier);
        }

        let response = self
            .client
            .post(format!("{API}/responses"))
            .bearer_auth(token)
            .header("session_id", id.to_string())
            .json(&ResponseRequest {
                input,
                parameters: request,
            })
            .send()
            .await?;
        Ok(response)
    }

    pub(crate) async fn respond(
        &self,
        session: &SessionInfo,
        settings: &ModelSettings,
        prompt: &str,
        items: &[Value],
        first_token: &mut Option<Instant>,
        mut delta: impl FnMut(ResponseDelta),
    ) -> Result<Response> {
        let response = self.send(session, settings, prompt, items).await?;
        let mut events = check_status(response).await?.bytes_stream().eventsource();

        let mut final_started = None;
        while let Some(event) = events.next().await {
            let event = match event {
                Ok(event) => event,
                Err(EventStreamError::Transport(error)) => {
                    return Err(anyhow::Error::new(error).context(InterruptedStream));
                }
                Err(error) => return Err(error).context("Could not read the Responses stream"),
            };
            if event.data == "[DONE]" {
                break;
            }
            let mut data: Value =
                serde_json::from_str(&event.data).context("Invalid Responses stream event")?;
            let kind = data["type"].as_str().unwrap_or(&event.event);
            // Item creation can precede actual streamed content by several seconds.
            if first_token.is_none()
                && kind
                    .rsplit_once('.')
                    .is_some_and(|(_, event)| event == "delta")
                && data["delta"].as_str().is_some_and(|text| !text.is_empty())
            {
                *first_token = Some(Instant::now());
            }
            match kind {
                "response.output_item.added" if data["item"]["type"] == "reasoning" => {
                    delta(ResponseDelta::ReasoningStarted);
                }
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    delta(ResponseDelta::ReasoningStarted);
                }
                "response.output_item.done" if data["item"]["type"] == "reasoning" => {
                    delta(ResponseDelta::ReasoningFinished);
                }
                "response.output_item.added"
                    if data["item"]["type"] == "message"
                        && data["item"]["role"]
                            .as_str()
                            .is_none_or(|role| role == "assistant") =>
                {
                    let phase = match data["item"]["phase"].as_str() {
                        Some("commentary") => Some(MessagePhase::Commentary),
                        Some("final_answer") => Some(MessagePhase::FinalAnswer),
                        _ => None,
                    };
                    if phase != Some(MessagePhase::Commentary) {
                        final_started.get_or_insert_with(Instant::now);
                    }
                    delta(ResponseDelta::MessageStarted(phase));
                }
                "response.output_text.delta" | "response.refusal.delta" => {
                    if let Some(text) = data["delta"].as_str() {
                        delta(ResponseDelta::Text(text.to_owned()));
                    }
                }
                "response.output_item.added" if data["item"]["type"] == "function_call" => {
                    delta(ResponseDelta::GeneratingTool);
                }
                "response.function_call_arguments.delta" => {
                    delta(ResponseDelta::GeneratingTool);
                }
                "response.completed" => {
                    let items = serde_json::from_value(data["response"]["output"].take())?;
                    let usage = serde_json::from_value(data["response"]["usage"].take())?;
                    let tier = data["response"]["service_tier"].as_str().map(str::to_owned);
                    return Ok(Response {
                        final_started,
                        items,
                        usage,
                        tier,
                    });
                }
                "response.failed" | "error" => {
                    let error = data.pointer("/response/error").unwrap_or(&data);
                    let message = error_message(error);
                    if is_input_error(error) {
                        return Err(anyhow::Error::new(RejectedTranscript).context(message));
                    }
                    bail!("{message}");
                }
                "response.incomplete" => {
                    let reason = data
                        .pointer("/response/incomplete_details/reason")
                        .and_then(Value::as_str);
                    bail!(
                        "OpenAI returned an incomplete response: {}",
                        reason.unwrap_or("unknown reason")
                    );
                }
                _ => {}
            }
        }

        Err(InterruptedStream.into())
    }
}

#[derive(Serialize)]
struct ResponseRequest<'a> {
    input: Vec<InputItem<'a>>,
    #[serde(flatten)]
    parameters: Value,
}

struct InputItem<'a>(&'a Value);

impl Serialize for InputItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(object) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in object {
            // Stored item IDs aren't usable with store: false. Prompt IDs are local metadata.
            if !matches!(key.as_str(), "id" | PROMPT_ID) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

async fn check_status(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let body: Value = response.json().await.unwrap_or_default();
    let error = &body["error"];
    let message = format!("OpenAI {status}: {}", error_message(error));
    if retryable(status) {
        return Err(anyhow::Error::new(InterruptedStream).context(message));
    }
    if status == StatusCode::BAD_REQUEST && is_input_error(error) {
        return Err(anyhow::Error::new(RejectedTranscript).context(message));
    }
    if status == StatusCode::UNAUTHORIZED {
        bail!("{message}. Run `bare login` to reconnect.");
    }
    bail!("{message}");
}

fn is_input_error(error: &Value) -> bool {
    error["type"] == "invalid_request_error"
        && error["param"].as_str().is_some_and(|param| {
            param == "input" || param.starts_with("input[") || param.starts_with("input.")
        })
}

fn error_message(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("Request failed");
    match error["code"].as_str() {
        Some(code) => format!("{message} ({code})"),
        None => message.to_owned(),
    }
}
