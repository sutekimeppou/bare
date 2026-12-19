use std::collections::BTreeMap;

use anyhow::Result;
use crossterm::event::KeyCode;

use super::{Command, Completion, Composer, Entry, View, prompt_preview};
use crate::mcp;

pub(super) enum Action {
    Complete(String, bool),
    Rewind(uuid::Uuid),
    Open(String),
    Mcp(Command),
    OpenAuthUrl,
    CopyAuthUrl,
    Inspect(String),
    None,
}

impl Completion {
    fn row(label: &str, description: &str, action: Action) -> Self {
        Self {
            label: prompt_preview(label, 512),
            description: description.to_owned(),
            detail: None,
            action,
        }
    }
}

#[derive(Default)]
pub(super) struct Picker {
    pub signing_in: Option<String>,
    pub auth_url: Option<String>,
    pub draft: Option<Composer>,
    pub servers: BTreeMap<String, mcp::McpServerView>,
    loaded: bool,
}

impl Picker {
    pub(super) fn tools(
        &mut self,
        name: &str,
        generation: u64,
        result: Result<Vec<rmcp::model::Tool>>,
    ) {
        let Some(server) = self
            .servers
            .get_mut(name)
            .filter(|v| v.generation == generation)
        else {
            return;
        };
        server.status = Some(match result {
            Ok(tools) => {
                let count = tools.len();
                server.tools = tools
                    .into_iter()
                    .map(|tool| {
                        let description = tool.description.as_deref().unwrap_or_default();
                        (tool.name.to_string(), prompt_preview(description, 512))
                    })
                    .collect();
                format!("{count} tool{}", if count == 1 { "" } else { "s" })
            }
            Err(error) => error.to_string(),
        });
    }

    fn selected<'a>(&self, argument: &'a str) -> Option<(&str, &mcp::McpServerView, &'a str)> {
        self.servers.iter().find_map(|(name, server)| {
            let rest = argument.strip_prefix(name)?.strip_prefix(' ')?;
            Some((name.as_str(), server, rest))
        })
    }

    pub(super) fn mcp_matches(&self, argument: &str) -> Vec<Completion> {
        use mcp::{
            Action::{Disable, Enable, Reconnect},
            AuthAction::{Cancel, Login, Logout},
            AuthState,
        };
        let row = Completion::row;
        let mut rows = Vec::new();
        if let Some((name, server, rest)) = self.selected(argument) {
            let auth = |a| Action::Mcp(Command::McpAuth(name.to_owned(), a));
            let manage = |a| Action::Mcp(Command::Mcp(name.to_owned(), a));
            let mut add = |label: &str, description: &str, action| {
                if label.starts_with(rest) {
                    rows.push(row(label, description, action));
                }
            };
            if self.signing_in.as_deref() == Some(name) {
                add("open", "Open sign-in URL", Action::OpenAuthUrl);
                add("copy", "Copy sign-in URL", Action::CopyAuthUrl);
                add("cancel", "Cancel sign-in", auth(Cancel));
            } else if server.disabled {
                add("enable", "Enable server", manage(Enable));
            } else if let Some(query) = rest.strip_prefix("tools ")
                && server.status.is_some()
            {
                let query = query.to_lowercase();
                for (tool, description) in &server.tools {
                    if tool.to_lowercase().contains(&query)
                        || description.to_lowercase().contains(&query)
                    {
                        let label = prompt_preview(tool, 512);
                        let inspect = Action::Inspect(format!("{label}  {description}"));
                        rows.push(row(&label, description, inspect));
                    }
                }
            } else {
                if let Some(status) = &server.status
                    && !server.tools.is_empty()
                {
                    let tools = Action::Open(format!("/mcp {name} tools "));
                    add("tools", &format!("Browse {status}"), tools);
                }
                if self.signing_in.is_none() {
                    match server.auth {
                        AuthState::Unavailable => (),
                        AuthState::Available => {
                            add("authenticate", "Sign in with browser", auth(Login));
                        }
                        AuthState::Saved => {
                            add("authenticate", "Sign in again", auth(Login));
                            add("logout", "Remove saved credentials", auth(Logout));
                        }
                    }
                }
                add("reconnect", "Restart connection", manage(Reconnect));
                add("disable", "Disable server", manage(Disable));
            }
        } else {
            for (name, server) in &self.servers {
                if name.starts_with(argument) {
                    let status = if self.signing_in.as_ref() == Some(name) {
                        "waiting for browser"
                    } else {
                        server.status.as_deref().unwrap_or("connecting")
                    };
                    rows.push(row(name, status, Action::Open(format!("/mcp {name} "))));
                }
            }
        }
        if rows.is_empty() {
            let message = if self.servers.is_empty() {
                "No MCP servers configured"
            } else {
                "No matches"
            };
            rows.push(row(message, "", Action::None));
        }
        rows
    }
}

impl View {
    fn picker_argument(&self, command: &str) -> Option<&str> {
        self.command_prefix()
            .and_then(|line| line.split_once(char::is_whitespace))
            .filter(|(name, _)| *name == command)
            .map(|(_, argument)| argument.trim_start())
    }

    pub(super) fn in_picker(&self, command: &str) -> bool {
        self.picker_argument(command).is_some()
    }

    pub(super) fn refresh_picker(&mut self) {
        if !self.in_picker("/history") {
            self.picker.draft = None;
        }
        if self.in_picker("/mcp") {
            if !self.picker.loaded {
                self.picker.loaded = true;
                let _ = self.commands.send(Command::LoadMcp);
            }
        } else if self.picker.loaded {
            self.picker.loaded = false;

            self.picker.servers.clear();
        }
    }

    pub(super) fn history_matches(&self, query: &str) -> Vec<Completion> {
        let query = query.to_lowercase();
        let now = crate::timestamp_ms();
        let mut matches: Vec<_> = self
            .history
            .iter()
            .rev()
            .filter_map(|entry| {
                let Entry::User {
                    text,
                    timestamp_ms,
                    prompt_id,
                    ..
                } = entry
                else {
                    return None;
                };
                if !query.is_empty() && !text.to_lowercase().contains(&query) {
                    return None;
                }
                let mut row = Completion::row(text, "", Action::Rewind(*prompt_id));
                let seconds = now.saturating_sub(*timestamp_ms) / 1000;
                row.detail = Some(match seconds {
                    0..60 => "now".into(),
                    60..3600 => format!("{}m", seconds / 60),
                    3600..86400 => format!("{}h", seconds / 3600),
                    _ => format!("{}d", seconds / 86400),
                });
                Some(row)
            })
            .collect();
        if matches.is_empty() {
            matches.push(Completion::row(
                if query.is_empty() {
                    "No earlier prompts"
                } else {
                    "No matches"
                },
                "",
                Action::None,
            ));
        }
        matches
    }

    pub(super) fn close_picker(&mut self) -> bool {
        if self.in_picker("/history") {
            self.composer = self.picker.draft.take().unwrap_or_default();
        } else if let Some(argument) = self.picker_argument("/mcp") {
            let parent = self.picker.selected(argument).map(|(name, _, rest)| {
                if rest.starts_with("tools ") {
                    format!("/mcp {name} ")
                } else {
                    "/mcp ".into()
                }
            });
            self.composer = parent.map_or_default(Composer::from_text);
        } else {
            return false;
        }
        self.last_escape = None;
        self.flash = None;
        true
    }

    pub(super) fn open_auth_url(&mut self) {
        self.flash = Some(match self.picker.auth_url.as_deref() {
            None => "Preparing sign-in URL".into(),
            Some(url) => match open::that_detached(url) {
                Ok(()) => "Complete sign-in in your browser".into(),
                Err(_) => "Could not open browser. Copy the sign-in URL instead".into(),
            },
        });
    }

    pub(super) fn pick(&mut self, action: Action, key: KeyCode) -> Result<()> {
        match action {
            Action::Complete(mut text, accepts_arguments) => {
                let opens_options = crate::commands::has_options(&text);
                if opens_options || (key == KeyCode::Tab && accepts_arguments) {
                    text.push(' ');
                }
                self.composer = Composer::from_text(text);
                if key == KeyCode::Enter && !opens_options {
                    self.submit()?;
                }
            }
            Action::Open(text) => {
                self.composer = Composer::from_text(text);
            }
            Action::Rewind(prompt) if key == KeyCode::Enter => {
                if self.status.is_working() {
                    self.flash =
                        Some("Wait for the current turn to finish before rewinding".into());
                } else {
                    self.close_picker();
                    self.begin_rewind(prompt)?;
                }
            }
            Action::OpenAuthUrl if key == KeyCode::Enter => self.open_auth_url(),
            Action::CopyAuthUrl if key == KeyCode::Enter => {
                self.flash = Some(match self.picker.auth_url.as_deref() {
                    Some(url) => super::copy_to_clipboard(url),
                    None => "Preparing sign-in URL".into(),
                });
            }
            Action::Mcp(command) if key == KeyCode::Enter => {
                if self.status.is_working() {
                    self.flash = Some("Wait for the current turn to finish".into());
                    return Ok(());
                }
                if let Command::McpAuth(name, mcp::AuthAction::Login) = &command {
                    self.picker.signing_in = Some(name.clone());
                    self.command_index = 0;
                    self.composer = Composer::from_text(format!("/mcp {name} "));
                } else {
                    self.close_picker();
                }
                self.command(command)?;
            }
            Action::Inspect(description) => self.flash = Some(description),
            _ => {}
        }
        Ok(())
    }
}
