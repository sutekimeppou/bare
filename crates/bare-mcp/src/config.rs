use anyhow::{Context, Result, ensure};
use bare_proto::McpServer;
use reqwest::Url;
pub trait Validate {
    fn validate(&self) -> Result<()>;
    fn has_authorization_header(&self) -> bool;
}

impl Validate for McpServer {
    fn validate(&self) -> Result<()> {
        match (
            self.command.as_deref(),
            self.url.as_deref(),
            self.transport.as_deref(),
        ) {
            (Some(command), None, None | Some("stdio")) if !command.is_empty() => {
                ensure!(
                    self.headers.is_empty() && self.oauth.is_none(),
                    "Stdio MCP servers cannot have headers or OAuth settings"
                );
            }
            (None, Some(url), None | Some("http" | "streamable-http")) => {
                let url = Url::parse(url).context("Invalid MCP URL")?;
                ensure!(
                    url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url)),
                    "MCP URL must use HTTPS unless it points to loopback"
                );
                ensure!(
                    url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none(),
                    "MCP URL cannot contain credentials or a fragment"
                );
            }
            _ => anyhow::bail!("Set either command for stdio or url for streamable HTTP"),
        }
        ensure!(
            self.timeout != Some(0),
            "MCP timeout must be at least one second"
        );
        Ok(())
    }

    fn has_authorization_header(&self) -> bool {
        self.headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
    }
}

pub fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

pub fn expand_env(mut value: &str) -> Result<String> {
    let mut expanded = String::new();
    while let Some((before, variable)) = value.split_once("${") {
        let (variable, rest) = variable
            .split_once('}')
            .context("Unclosed environment variable reference")?;
        expanded.push_str(before);
        expanded.push_str(
            &std::env::var(variable)
                .with_context(|| format!("Set the {variable} environment variable"))?,
        );
        value = rest;
    }
    expanded.push_str(value);
    Ok(expanded)
}
