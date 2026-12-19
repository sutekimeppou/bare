mod cli;
mod relay;
mod stream;
mod transcript;

use crate::{
    app::Event,
    chat::{Entry, Model, SessionInfo},
    config::ModelSettings,
    provider::{self, Response},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead as _, Write as _},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, OnceCell},
    time::timeout,
};
use uuid::Uuid;

pub fn inventory() -> Result<()> {
    let tools = provider::tools().map(|tool| {
        json!({
            "name": tool["name"],
            "description": tool["description"],
            "inputSchema": tool["parameters"]
        })
    });
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let result = match request["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"bare","version":env!("CARGO_PKG_VERSION")}})
            }
            Some("tools/list") => json!({"tools":tools}),
            Some("tools/call") => {
                json!({"isError":true,"content":[{"type":"text","text":"Denied: only Bare executes tools."}]})
            }
            _ => json!({}),
        };
        writeln!(
            stdout,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"result":result})
        )?;
    }
    Ok(())
}

#[derive(Default)]
pub struct Claude {
    catalog: OnceCell<Result<Vec<cli::Route>, String>>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    session: Option<(Uuid, String)>,
    systems: Option<Vec<Value>>,
    warm: Option<Worker>,
    billing: Billing,
}

#[derive(Default)]
struct Billing {
    blocked: Option<String>,
    warning: Option<String>,
}

impl Claude {
    async fn routes(&self, cwd: &Path) -> Result<&[cli::Route]> {
        let result = self
            .catalog
            .get_or_init(|| async {
                let load = async {
                    cli::check(cwd).await?;
                    timeout(Duration::from_secs(20), cli::discover(cwd))
                        .await
                        .context("Claude Code model discovery timed out")?
                };
                load.await.map_err(|e: anyhow::Error| format!("{e:#}"))
            })
            .await;
        result.as_deref().map_err(|e| anyhow::anyhow!("{e}"))
    }

    pub async fn models(&self, cwd: &Path) -> Result<Vec<Model>> {
        Ok(self
            .routes(cwd)
            .await?
            .iter()
            .map(|r| r.model.clone())
            .collect())
    }

    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.catalog
            .get()?
            .as_ref()
            .ok()?
            .iter()
            .find(|r| r.model.slug == model)?
            .model
            .context_window
    }

    pub async fn respond(
        &self,
        session: &SessionInfo,
        settings: &ModelSettings,
        prompt: &str,
        items: &[Value],
        first: &mut Option<Instant>,
        mut emit: impl FnMut(Event),
    ) -> Result<Response> {
        let routes = self.routes(&session.cwd).await?;
        let route = session
            .model
            .strip_prefix("claude/")
            .context("Invalid Claude model")?;
        let model = routes
            .iter()
            .find(|r| r.model.slug == session.model)
            .map_or(route, |r| &r.resolved);
        let effort = settings.reasoning_effort.as_deref();
        let mut state = self.state.lock().await;
        let state = &mut *state;
        if let Some(reason) = &state.billing.blocked {
            bail!("{reason}");
        }
        if state
            .session
            .as_ref()
            .is_none_or(|(id, active)| *id != session.id || active != model)
        {
            state.session = Some((session.id, model.to_owned()));
            state.systems = None;
            state.warm = None;
        }
        let key = json!([session.id, session.cwd, route, model, prompt, effort]);
        let mut warm = state.warm.take().filter(|w| w.matches(&key, items));
        loop {
            let messages =
                transcript::messages(items, model).context(provider::RejectedTranscript)?;
            let continuing = warm.is_some();
            let mut worker = match warm.take() {
                Some(w) => w,
                None => Worker::start(&session.cwd, route, prompt, effort).await?,
            };
            let mut forwarded = false;
            let turn = worker.turn(
                messages,
                model,
                continuing,
                state,
                &mut forwarded,
                first,
                &mut emit,
            );
            let result = timeout(Duration::from_secs(600), turn)
                .await
                .context("Claude Code turn timed out")
                .and_then(std::convert::identity);
            match result {
                Ok(response) => {
                    if let Some(text) = state.billing.warning.take() {
                        emit(Event::Entry(Entry::Notice { text }));
                    }
                    worker.len = items.len() + response.items.len();
                    worker.prefix = digest(&key, items.iter().chain(&response.items));
                    if !worker.relay.denied() && !response.items.is_empty() {
                        state.warm = Some(worker);
                    }
                    return Ok(response);
                }
                // Never retry once a request might have reached Anthropic.
                Err(_)
                    if continuing
                        && !forwarded
                        && first.is_none()
                        && state.billing.blocked.is_none() => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn digest<'a>(key: &'a Value, items: impl Iterator<Item = &'a Value>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for value in std::iter::once(key).chain(items) {
        serde_json::to_writer(&mut hash, value).expect("JSON value");
    }
    hash.finalize().into()
}

struct Worker {
    cli: cli::Process,
    relay: relay::Relay,
    _prompt: tempfile::NamedTempFile,
    created: Instant,
    len: usize,
    prefix: [u8; 32],
}
impl Worker {
    async fn start(cwd: &Path, model: &str, prompt: &str, effort: Option<&str>) -> Result<Self> {
        let relay = relay::Relay::bind().await?;
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(prompt.as_bytes())?;
        let cli = cli::Process::spawn(cwd, model, Some((&relay.url, file.path(), effort)))?;
        Ok(Self {
            cli,
            relay,
            _prompt: file,
            created: Instant::now(),
            len: 0,
            prefix: [0; 32],
        })
    }

    fn matches(&self, key: &Value, items: &[Value]) -> bool {
        self.created.elapsed() < Duration::from_secs(300)
            && items.len() > self.len
            && items[self.len..].iter().all(|item| {
                item["type"] == "function_call_output"
                    || matches!(item["role"].as_str(), Some("user" | "developer" | "system"))
            })
            && self.prefix == digest(key, items[..self.len].iter())
    }

    async fn turn(
        &mut self,
        messages: Vec<Value>,
        model: &str,
        continuing: bool,
        state: &mut State,
        forwarded: &mut bool,
        first: &mut Option<Instant>,
        emit: &mut impl FnMut(Event),
    ) -> Result<Response> {
        let (last, history) = messages.split_last().context("Empty Claude transcript")?;
        if !continuing {
            for message in history {
                let frame = transcript::frame(message, false, model);
                self.cli.write(&frame).await?;
                if message["role"] == "user" {
                    let result = result(&mut self.cli, &frame["uuid"], &mut state.billing).await?;
                    ensure!(
                        result["num_turns"] == 0 && result["is_error"] != true,
                        "Claude rejected history replay: {}",
                        result["result"]
                    );
                }
            }
        }
        let frame = transcript::frame(last, true, model);
        let exchange = self.relay.arm();
        self.cli.write(&frame).await?;
        let mut native = std::pin::pin!(result(&mut self.cli, &frame["uuid"], &mut state.billing));
        let request = tokio::select! {
            biased;
            exchange = exchange => exchange.context("Claude relay closed")?,
            result = &mut native => {
                let result = result?;
                bail!("Claude Code stopped before contacting Anthropic: {} {} {}",result["subtype"],result["result"], result["errors"]);
            }
        };
        // Drain stream-json while forwarding: a full stdout pipe would stop the
        // CLI reading SSE and in turn stall the upstream connection.
        let (response, result) = tokio::try_join!(
            relay::forward(
                request,
                messages,
                &mut state.systems,
                model,
                forwarded,
                first,
                emit
            ),
            native,
        )?;
        let tool_boundary = result["subtype"] == "error_max_turns"
            && response.items.iter().any(|i| i["type"] == "function_call");
        ensure!(
            self.relay.denied()
                || tool_boundary
                || (result["subtype"] == "success" && result["is_error"] != true),
            "Claude Code failed: {} {} {}",
            result["subtype"],
            result["result"],
            result["errors"]
        );
        Ok(response)
    }
}

async fn result(cli: &mut cli::Process, uuid: &Value, billing: &mut Billing) -> Result<Value> {
    loop {
        let event = cli.next().await?;
        match event["type"].as_str() {
            Some("rate_limit_event") => {
                let info = &event["rate_limit_info"];
                let reset = info["resetsAt"].as_u64().map_or_default(|s| {
                    format!(
                        "; resets at {s} (in {} minutes)",
                        s.saturating_sub(crate::now().as_secs()).div_ceil(60)
                    )
                });
                if info["isUsingOverage"] == true {
                    let reason = format!(
                        "Claude billing: this request used overage (usage credits){reset}. Further requests stopped. Disable usage credits at claude.ai/settings/usage before restarting Bare."
                    );
                    billing.blocked = Some(reason.clone());
                    bail!("{reason}");
                }
                if info["status"] == "allowed_warning" {
                    let limit = info["rateLimitType"].as_str().unwrap_or("plan");
                    billing.warning =
                        Some(format!("Claude is approaching its {limit} limit{reset}."));
                }
                if info["status"] == "rejected" {
                    bail!("Claude rate limit reached{reset}: {info}");
                }
            }
            Some("result")
                if event["user_message_uuids"]
                    .as_array()
                    .is_none_or(|ids| ids.is_empty() || ids.contains(uuid)) =>
            {
                return Ok(event);
            }
            _ => {}
        }
    }
}
