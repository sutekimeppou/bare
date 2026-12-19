use crate::{
    chat::{Model, ReasoningLevel},
    process,
};
use anyhow::{Context, Result, bail, ensure};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;

fn command(cwd: &Path) -> Result<Command> {
    for key in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_FOUNDRY_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
        "ANTHROPIC_CUSTOM_HEADERS",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        ensure!(
            std::env::var_os(key).is_none_or(|s| s.is_empty()),
            "Claude subscription conflicts with {key}"
        );
    }
    for key in [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        ensure!(
            std::env::var(key).ok().is_none_or(|s| matches!(
                s.to_lowercase().as_str(),
                "" | "0" | "false" | "off" | "no"
            )),
            "Claude subscription conflicts with {key}"
        );
    }
    let mut cmd = Command::new("claude");
    process::remove_secrets(&mut cmd, None);
    process::detach(&mut cmd);
    cmd.current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_CODE_EXTRA_BODY")
        .envs([
            ("ENABLE_TOOL_SEARCH", "false"),
            ("DISABLE_AUTOUPDATER", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
            ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
            ("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1"),
            ("CLAUDE_CODE_DISABLE_ATTACHMENTS", "1"),
            ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
            ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
            ("CLAUDE_CODE_MAX_RETRIES", "0"),
            ("DISABLE_AUTO_COMPACT", "1"),
            ("DISABLE_COMPACT", "1"),
            ("CLAUDE_CODE_TOTAL_TOKENS_REMINDER", "off"),
            ("CLAUDE_CODE_SILENT_TURN_REMINDER", "off"),
        ]);
    Ok(cmd)
}

pub async fn check(cwd: &Path) -> Result<()> {
    let output = timeout(
        Duration::from_secs(15),
        command(cwd)?.args(["auth", "status"]).output(),
    )
    .await
    .context("Claude login check timed out")?
    .context("Cannot run `claude auth status`")?;
    let status: Value =
        serde_json::from_slice(&output.stdout).context("Invalid `claude auth status` response")?;
    ensure!(
        status["loggedIn"] == true,
        "Not signed into Claude Code. Run `claude auth login`."
    );
    ensure!(
        status["subscriptionType"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
            && status["authMethod"]
                .as_str()
                .is_none_or(|s| s == "claude.ai")
            && status["apiProvider"]
                .as_str()
                .is_none_or(|s| s == "firstParty"),
        "Claude Code is not using a Claude subscription"
    );
    Ok(())
}

pub struct Process {
    child: Option<Child>,
    lines: Lines<BufReader<ChildStdout>>,
    stderr: AbortOnDropHandle<String>,
}

impl Drop for Process {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let Some(id) = child.id() else { return };
        let pid = Pid::from_raw(id.cast_signed());
        let _ = killpg(pid, Signal::SIGTERM);
        // The runtime waits for blocking tasks on exit. Give Claude Code time to
        // unlink its sockets and temporary session files, even on cancellation.
        tokio::task::spawn_blocking(move || {
            for _ in 0..40 {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = killpg(pid, Signal::SIGKILL);
            let _ = tokio::runtime::Handle::current().block_on(child.wait());
        });
    }
}

impl Process {
    pub fn spawn(
        cwd: &Path,
        model: &str,
        worker: Option<(&str, &Path, Option<&str>)>,
    ) -> Result<Self> {
        let mut cmd = command(cwd)?;
        cmd.args([
            "-p",
            "--model",
            model,
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--tools",
            "",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
            "--no-session-persistence",
        ]);
        let mut mcp = json!({"mcpServers":{}});
        if let Some((url, prompt, effort)) = worker {
            cmd.env("ANTHROPIC_BASE_URL", url)
                .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                .env("DISABLE_TELEMETRY", "1")
                .args([
                    "--include-partial-messages",
                    "--max-turns",
                    "1",
                    "--system-prompt-file",
                ])
                .arg(prompt);
            if let Some(effort) = effort {
                cmd.args(["--effort", effort]);
            }
            mcp["mcpServers"]["bare"] =
                json!({"command":std::env::current_exe()?,"args":["tool-inventory"]});
        }
        let mut child = cmd
            .arg("--mcp-config")
            .arg(mcp.to_string())
            .spawn()
            .context("Cannot start `claude -p`")?;
        let lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stderr = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut buf = [0; 4096];
            let mut tail = Vec::new();
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                tail.extend_from_slice(&buf[..n]);
                tail.drain(..tail.len().saturating_sub(4096));
            }
            String::from_utf8_lossy(&tail).trim().to_string()
        }));
        Ok(Self {
            child: Some(child),
            lines,
            stderr,
        })
    }

    pub async fn write(&mut self, frame: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(frame)?;
        line.push(b'\n');
        self.child
            .as_mut()
            .expect("live child")
            .stdin
            .as_mut()
            .expect("piped stdin")
            .write_all(&line)
            .await
            .context("Claude Code closed stdin")
    }

    pub async fn next(&mut self) -> Result<Value> {
        loop {
            let Some(line) = self.lines.next_line().await? else {
                let detail = timeout(Duration::from_millis(500), &mut self.stderr)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                bail!("Claude Code exited before completing the request: {detail}");
            };
            if !line.is_empty() {
                return serde_json::from_str(&line)
                    .context("Invalid Claude Code stream-json event");
            }
        }
    }
}

pub struct Route {
    pub model: Model,
    pub resolved: String,
}

pub async fn discover(cwd: &Path) -> Result<Vec<Route>> {
    let mut cli = Process::spawn(cwd, "default", None)?;
    cli.write(&json!({"type":"control_request","request_id":"catalog","request":{"subtype":"initialize"}})).await?;
    cli.write(&json!({"type":"user","shouldQuery":false,"message":{"role":"user","content":[{"type":"text","text":"model-catalog-probe"}]}})).await?;
    loop {
        let event = cli.next().await?;
        let response = &event["response"];
        if event["type"] != "control_response" || response["request_id"] != "catalog" {
            continue;
        }
        let rows = response["response"]["models"]
            .as_array()
            .context("Claude Code returned no model catalog")?;
        let mut routes = Vec::new();
        for row in rows {
            let Some(route) = row["value"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let resolved = row["resolvedModel"].as_str().unwrap_or(route).to_owned();
            let large = route.ends_with("[1m]")
                || row["description"]
                    .as_str()
                    .is_some_and(|s| s.contains("1M context"));
            let levels = row["supportedEffortLevels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|s| ReasoningLevel::Name(s.into()))
                .collect();
            routes.push(Route {
                resolved,
                model: Model {
                    slug: format!("claude/{route}"),
                    context_window: Some(if large { 1_000_000 } else { 200_000 }),
                    supported_reasoning_levels: Some(levels),
                    visibility: None,
                },
            });
        }
        ensure!(
            !routes.is_empty(),
            "Claude Code returned an empty model catalog"
        );
        return Ok(routes);
    }
}
