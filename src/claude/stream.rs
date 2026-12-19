use crate::{
    app::Event,
    chat::{InputDetails, Usage},
    provider::Response,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Instant;

#[derive(Default)]
pub struct Capture {
    blocks: Vec<Value>,
    arguments: String,
    usage: Value,
    stop: Option<String>,
    stop_details: Value,
    started: Option<Instant>,
    complete: bool,
}

impl Capture {
    pub fn event(
        &mut self,
        data: &str,
        first: &mut Option<Instant>,
        emit: &mut impl FnMut(Event),
    ) -> Result<()> {
        if data == "[DONE]" {
            return Ok(());
        }
        let mut event: Value =
            serde_json::from_str(data).context("Invalid Anthropic stream event")?;
        match event["type"].as_str() {
            Some("error") => bail!("Anthropic stream error: {}", event["error"]),
            Some("message_start") => self.usage = event["message"]["usage"].take(),
            Some("content_block_start") => {
                let block = event["content_block"].take();
                ensure!(
                    event["index"] == self.blocks.len(),
                    "Unexpected Anthropic block index"
                );
                match block["type"].as_str() {
                    Some("text") => {
                        self.started.get_or_insert_with(Instant::now);
                        emit(Event::MessageStarted(None));
                    }
                    Some("thinking" | "redacted_thinking") => emit(Event::Status(Some("Thinking"))),
                    _ => emit(Event::Status(Some("Working"))),
                }
                self.blocks.push(block);
            }
            Some("content_block_delta") => {
                first.get_or_insert_with(Instant::now);
                let block = self.blocks.last_mut().context("Missing Anthropic block")?;
                let delta = &event["delta"];
                if let Some(part) = delta["partial_json"].as_str() {
                    self.arguments.push_str(part);
                }
                for key in ["text", "thinking", "signature"] {
                    if let Some(part) = delta[key].as_str() {
                        if key == "text" {
                            emit(Event::Status(Some("Working")));
                            emit(Event::Delta(part.to_owned()));
                        }
                        if !block[key].is_string() {
                            block[key] = json!("");
                        }
                        if let Value::String(s) = &mut block[key] {
                            s.push_str(part);
                        }
                    }
                }
            }
            Some("content_block_stop") => {
                if !self.arguments.is_empty() {
                    self.blocks.last_mut().context("Missing tool block")?["input"] =
                        serde_json::from_str(&self.arguments)
                            .context("Invalid Claude tool arguments")?;
                    self.arguments.clear();
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop = Some(reason.to_owned());
                }
                if !event["delta"]["stop_details"].is_null() {
                    self.stop_details = event["delta"]["stop_details"].take();
                }
                if let Some(fields) = event["usage"].as_object() {
                    for (key, value) in fields {
                        self.usage[key] = value.clone();
                    }
                }
            }
            Some("message_stop") => self.complete = true,
            _ => {}
        }
        Ok(())
    }

    pub fn finish(self, model: &str) -> Result<Response> {
        ensure!(
            self.complete && self.arguments.is_empty(),
            "Anthropic stream ended before message_stop"
        );
        let reason = self.stop.context("Anthropic did not send a stop reason")?;
        let mut items = Vec::new();
        let mut calls = false;
        for block in self.blocks {
            match block["type"].as_str() {
                Some("text") => {
                    let s = block["text"].as_str().context("Missing Claude text")?;
                    if !s.trim().is_empty() {
                        items.push(json!({
                            "type":"message", "role":"assistant",
                            "content":[{"type":"output_text","text":s}]
                        }));
                    }
                }
                Some("thinking" | "redacted_thinking") => {
                    items.push(json!({"type":"reasoning","_claude_model":model,"content":block}));
                }
                Some("tool_use") => {
                    let name = match block["name"].as_str() {
                        Some("mcp__bare__python") => "python",
                        Some("mcp__bare__wait") => "wait",
                        _ => bail!("Unexpected Claude tool: {}", block["name"]),
                    };
                    ensure!(
                        block["id"].is_string() && block["input"].is_object(),
                        "Invalid Claude tool call"
                    );
                    items.push(json!({
                        "type":"function_call", "namespace":"bare", "name":name,
                        "call_id":block["id"], "arguments":block["input"].to_string()
                    }));
                    calls = true;
                }
                _ => bail!("Unsupported Claude block: {}", block["type"]),
            }
        }
        ensure!(
            matches!(reason.as_str(), "end_turn" | "stop_sequence" | "tool_use")
                && (reason == "tool_use") == calls,
            "Claude stopped ({reason}){}: {}",
            if self.stop_details.is_null() {
                String::new()
            } else {
                format!(" {}", self.stop_details)
            },
            items
                .iter()
                .filter_map(|i| i["content"][0]["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let cached = self.usage["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or_default();
        let created = self.usage["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or_default();
        let usage = Usage {
            input_tokens: self.usage["input_tokens"]
                .as_u64()
                .context("Missing Claude input usage")?
                + cached
                + created,
            output_tokens: self.usage["output_tokens"]
                .as_u64()
                .context("Missing Claude output usage")?,
            input_tokens_details: Some(InputDetails {
                cached_tokens: Some(cached),
            }),
            output_tokens_details: None,
        };
        Ok(Response {
            items,
            usage: Some(usage),
            final_started: self.started,
            tier: self.usage["service_tier"].as_str().map(str::to_owned),
        })
    }
}
