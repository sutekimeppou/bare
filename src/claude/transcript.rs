use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn call_id(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        id.into()
    } else {
        format!("{:x}", Sha256::digest(id))
    }
}

fn text(s: &str) -> Value {
    json!({"type":"text","text":s})
}

fn blocks(content: &Value) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    let parts = content
        .as_array()
        .map_or_else(|| std::slice::from_ref(content), Vec::as_slice);
    for part in parts {
        if let Some(s) = part
            .as_str()
            .or_else(|| part["text"].as_str())
            .or_else(|| part["refusal"].as_str())
        {
            if !s.trim().is_empty() {
                result.push(text(s));
            }
        } else if part["type"] == "input_image" {
            let (mime, data) = part["image_url"]
                .as_str()
                .and_then(|s| s.strip_prefix("data:"))
                .and_then(|s| s.split_once(";base64,"))
                .context("Expected a base64 image data URL")?;
            result.push(
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}),
            );
        } else {
            anyhow::bail!("Unsupported transcript content: {}", part["type"]);
        }
    }
    Ok(result)
}

fn append(messages: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if messages.last().is_none_or(|m| m["role"] != role) {
        messages.push(json!({"role":role,"content":[]}));
    }
    let content = messages.last_mut().expect("message")["content"]
        .as_array_mut()
        .expect("blocks");
    // Claude Code can coalesce adjacent text blocks. Keep separate notices
    // readable even if the wire representation later becomes a single string.
    if role == "user"
        && parts[0]["type"] == "text"
        && let Some(Value::String(s)) = content.last_mut().and_then(|b| b.get_mut("text"))
    {
        s.push_str("\n\n");
    }
    content.extend(parts);
}

fn missing_results(messages: &mut Vec<Value>, pending: &mut Vec<String>) {
    for id in pending.drain(..) {
        append(
            messages,
            "user",
            vec![
                json!({"type":"tool_result","tool_use_id":id,"is_error":true,"content":"Tool execution was interrupted."}),
            ],
        );
    }
}

// Bare's transcript remains authoritative. In particular, a Claude Code worker may
// merge, decorate or entirely omit user messages during zero-turn replay.
pub fn messages(items: &[Value], model: &str) -> Result<Vec<Value>> {
    let mut messages = Vec::new();
    let mut pending = Vec::new();
    for item in items {
        if matches!(
            item["status"].as_str(),
            Some("failed" | "aborted" | "error" | "incomplete")
        ) {
            continue;
        }
        match item["type"].as_str() {
            Some("reasoning") => {
                if item["_claude_model"] == model
                    && matches!(
                        item["content"]["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    )
                {
                    let mut thinking = item["content"].clone();
                    thinking
                        .as_object_mut()
                        .expect("thinking block")
                        .remove("cache_control");
                    append(&mut messages, "assistant", vec![thinking]);
                }
            }
            Some("function_call") => {
                let id = call_id(item["call_id"].as_str().context("Missing tool call ID")?);
                let name = item["name"].as_str().context("Missing tool name")?;
                let input: Value = serde_json::from_str(
                    item["arguments"]
                        .as_str()
                        .context("Missing tool arguments")?,
                )?;
                append(
                    &mut messages,
                    "assistant",
                    vec![
                        json!({"type":"tool_use","id":id,"name":format!("mcp__bare__{name}"),"input":input}),
                    ],
                );
                pending.push(id);
            }
            Some("function_call_output") => {
                let id = call_id(item["call_id"].as_str().context("Missing tool result ID")?);
                if let Some(pos) = pending.iter().position(|s| s == &id) {
                    pending.remove(pos);
                    let content = blocks(&item["output"])?;
                    append(
                        &mut messages,
                        "user",
                        vec![
                            json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":item["is_error"]==true}),
                        ],
                    );
                }
            }
            _ if item["role"] == "assistant" => {
                append(&mut messages, "assistant", blocks(&item["content"])?);
            }
            _ if matches!(item["role"].as_str(), Some("user" | "developer" | "system")) => {
                missing_results(&mut messages, &mut pending);
                append(&mut messages, "user", blocks(&item["content"])?);
            }
            _ => anyhow::bail!("Unsupported transcript item: {}", item["type"]),
        }
    }
    missing_results(&mut messages, &mut pending);
    ensure!(
        messages.last().is_some_and(|m| m["role"] == "user"),
        "Expected a non-empty user prompt or tool result"
    );
    if messages[0]["role"] != "user" {
        messages.insert(
            0,
            json!({"role":"user","content":[text("[Previous context omitted]")]}),
        );
    }
    Ok(messages)
}

pub fn frame(message: &Value, query: bool, model: &str) -> Value {
    let mut frame = json!({"type":message["role"],"message":message,"uuid":uuid::Uuid::new_v4()});
    if message["role"] == "assistant" {
        if message["content"].as_array().is_some_and(|a| {
            a.iter()
                .any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        }) {
            frame["message"]["model"] = json!(model);
        }
    } else {
        frame["shouldQuery"] = json!(query);
        for block in frame["message"]["content"]
            .as_array_mut()
            .expect("user blocks")
        {
            if let Some(s) = block["text"]
                .as_str()
                .filter(|s| s.trim_start().starts_with('/'))
            {
                block["text"] = json!(format!("\u{200b}{s}"));
            }
        }
    }
    frame
}

// Preserve native image resizing and eviction, not injected text. A missing
// block (including an error result flattened to text) keeps its original data.
fn media(canonical: &mut Vec<Value>, wire: &[Value]) {
    let mut images = wire.iter().enumerate().filter(|(_, b)| {
        b["type"] == "image"
            || b["text"]
                .as_str()
                .is_some_and(|s| s.starts_with("[media removed:"))
    });
    let mut i = 0;
    while i < canonical.len() {
        let block = &mut canonical[i];
        if block["type"] == "tool_result" {
            if let Some(parts) = wire
                .iter()
                .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == block["tool_use_id"])
                .and_then(|b| b["content"].as_array())
                && let Some(content) = block["content"].as_array_mut()
            {
                media(content, parts);
            }
        } else if block["type"] == "image"
            && let Some((pos, native)) = images.next()
        {
            *block = native.clone();
            block
                .as_object_mut()
                .expect("media")
                .remove("cache_control");
            if let Some(note) = wire
                .get(pos + 1)
                .and_then(|b| b["text"].as_str())
                .filter(|s| s.starts_with("[Image: original "))
                && !canonical.get(i + 1).is_some_and(|b| {
                    b["text"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("[Image: original "))
                })
            {
                canonical.insert(i + 1, text(note));
            }
        }
        i += 1;
    }
}

// Recent workers place the environment just after the first user. Older
// versions add a standalone date at the tail, including on tool continuations.
fn initial_system(wire: &[Value]) -> Vec<Value> {
    let mut blocks = Vec::<String>::new();
    let mut date = None;
    let initial = wire.iter().skip(1).take_while(|m| m["role"] == "system");
    let trailing = wire.iter().rev().take_while(|m| m["role"] == "system");
    for msg in initial.chain(trailing) {
        let parts = &msg["content"];
        for part in parts
            .as_array()
            .map_or_else(|| std::slice::from_ref(parts), Vec::as_slice)
        {
            let Some(s) = part.as_str().or_else(|| part["text"].as_str()) else {
                continue;
            };
            let s = s.trim();
            if s.starts_with("Today's date is") {
                date.get_or_insert(s);
            } else if !s.is_empty()
                && !s.starts_with("<system-reminder>")
                && !blocks.iter().any(|prior| {
                    prior == s
                        || (s.starts_with("# Environment") && prior.starts_with("# Environment"))
                })
            {
                blocks.push(s.to_owned());
            }
        }
    }
    // A cold replay can split the date from the environment even when the
    // original request had them together. Normalize both to the same prefix.
    if let Some(date) = date
        && !blocks.iter().any(|s| s.contains("Today's date is"))
    {
        if let Some(env) = blocks.iter_mut().find(|s| s.starts_with("# Environment")) {
            env.push_str("\n\n");
            env.push_str(date);
        } else {
            blocks.push(date.to_owned());
        }
    }
    blocks
        .into_iter()
        .map(|s| json!({"role":"system","content":[text(&s)]}))
        .collect()
}

pub fn restore(
    body: &mut Value,
    mut messages: Vec<Value>,
    systems: &mut Option<Vec<Value>>,
) -> Result<()> {
    let wire = body["messages"]
        .as_array_mut()
        .context("Claude Code sent no messages")?;
    for message in wire.iter_mut().filter(|m| m["role"] == "user") {
        if let Some(s) = message["content"].as_str() {
            message["content"] = Value::Array(vec![text(s)]);
        }
    }
    let systems = systems.get_or_insert_with(|| initial_system(wire));
    let mut turns = wire.split(|m| {
        m["role"] == "assistant"
            && m["content"] != "(no content)"
            && m["content"][0]["text"] != "(no content)"
    });
    for message in messages.iter_mut().filter(|m| m["role"] == "user") {
        if let Some(parts) = turns
            .next()
            .and_then(|turn| turn.iter().find(|m| m["role"] == "user"))
            .and_then(|m| m["content"].as_array())
        {
            media(
                message["content"].as_array_mut().expect("user blocks"),
                parts,
            );
        }
    }
    messages.splice(1..1, systems.iter().cloned());
    // Only top-level tool definitions, system blocks and message content blocks
    // are cache positions. Never walk arbitrary tool inputs or JSON schemas.
    let mut remaining = 4;
    for key in ["tools", "system"] {
        if let Some(prefix) = body[key].as_array_mut() {
            for b in prefix {
                if b.get("cache_control").is_some() {
                    if remaining > 1 {
                        remaining -= 1;
                    } else {
                        b.as_object_mut().expect("marker").remove("cache_control");
                    }
                }
            }
        }
    }
    for msg in messages
        .iter_mut()
        .rev()
        .filter(|m| m["role"] == "user")
        .take(remaining.min(2))
    {
        if let Some(last) = msg["content"].as_array_mut().and_then(|a| a.last_mut()) {
            last["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    body["messages"] = Value::Array(messages);
    if body["thinking"]["type"] == "disabled" {
        body.as_object_mut().expect("request").remove("thinking");
    }
    Ok(())
}
