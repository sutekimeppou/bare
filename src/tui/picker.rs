use std::collections::BTreeMap;
use std::time::SystemTime;

use anyhow::{Context, Result};
use crossterm::event::KeyCode;
use tokio::task::JoinSet;

use super::{Builtin, Command, Completion, Composer, Entry, Status, View, prompt_preview};
use crate::mcp;

#[derive(Clone)]
pub(super) enum Action {
    Complete(String, bool),
    Rewind(usize),
    Open(String),
    Manage(String, mcp::Action),
    Auth(String, mcp::AuthAction),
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

pub(super) struct Server {
    status: Option<String>,
    tools: Vec<(String, String)>,
}

#[derive(Default)]
pub(super) struct Picker {
    pub signing_in: Option<String>,
    pub auth_url: Option<String>,
    pub draft: Option<Composer>,
    pub monitors: BTreeMap<String, mcp::Monitor>,
    pub servers: BTreeMap<String, Server>,
    pub loads: JoinSet<(String, Server)>,
    loaded: bool,
}

impl Picker {
    pub(super) fn load(&mut self) {
        self.loaded = true;
        self.loads = JoinSet::new();
        self.servers.clear();
        for (name, monitor) in &self.monitors {
            self.servers.insert(
                name.clone(),
                Server {
                    status: None,
                    tools: vec![],
                },
            );
            let name = name.clone();
            let monitor = monitor.clone();
            self.loads.spawn(async move {
                let server = match monitor.tools().await {
                    Ok(tools) => Server {
                        status: Some(format!(
                            "{} tool{}",
                            tools.len(),
                            if tools.len() == 1 { "" } else { "s" }
                        )),
                        tools: tools
                            .into_iter()
                            .map(|tool| {
                                let description = prompt_preview(
                                    tool.description.as_deref().unwrap_or_default(),
                                    512,
                                );
                                (tool.name.into_owned(), description)
                            })
                            .collect(),
                    },
                    Err(status) => Server {
                        status: Some(status.into()),
                        tools: vec![],
                    },
                };
                (name, server)
            });
        }
    }

    fn selected<'a>(&self, argument: &'a str) -> Option<(&str, &Server, &'a str)> {
        self.servers.iter().find_map(|(name, server)| {
            let rest = argument.strip_prefix(name)?.strip_prefix(' ')?;
            Some((name.as_str(), server, rest))
        })
    }

    pub(super) fn mcp_matches(&self, argument: &str) -> Vec<Completion> {
        let row = Completion::row;
        let mut rows = Vec::new();
        if let Some((name, server, rest)) = self.selected(argument) {
            if self.signing_in.as_deref() == Some(name) {
                rows.push(row("open", "Open sign-in URL", Action::OpenAuthUrl));
                rows.push(row("copy", "Copy sign-in URL", Action::CopyAuthUrl));
                rows.push(row(
                    "cancel",
                    "Cancel sign-in",
                    Action::Auth(name.to_owned(), mcp::AuthAction::Cancel),
                ));
                rows.retain(|item| item.label.starts_with(rest));
                if rows.is_empty() {
                    rows.push(row("No matches", "", Action::None));
                }
                return rows;
            }
            let monitor = &self.monitors[name];
            let auth = |action| Action::Auth(name.to_owned(), action);
            let login = match monitor.auth {
                mcp::AuthState::Unavailable => None,
                mcp::AuthState::Available => Some("Sign in with browser"),
                mcp::AuthState::Saved => Some("Sign in again"),
            };
            let login = login
                .filter(|_| self.signing_in.is_none() && !monitor.disabled)
                .map(|description| row("authenticate", description, auth(mcp::AuthAction::Login)));
            let Some(status) = &server.status else {
                if let Some(login) = login
                    && "authenticate".starts_with(rest)
                {
                    return vec![login];
                }
                return vec![row("connecting", "", Action::None)];
            };
            if let Some(query) = rest.strip_prefix("tools ") {
                let query = query.to_lowercase();
                for (tool, description) in &server.tools {
                    if tool.to_lowercase().contains(&query)
                        || description.to_lowercase().contains(&query)
                    {
                        rows.push(row(
                            tool,
                            description,
                            Action::Inspect(format!(
                                "{}  {description}",
                                prompt_preview(tool, 512)
                            )),
                        ));
                    }
                }
            } else {
                let manage = |action| Action::Manage(name.to_owned(), action);
                if monitor.disabled {
                    rows.push(row("enable", "Enable server", manage(mcp::Action::Enable)));
                } else {
                    if !server.tools.is_empty() {
                        rows.push(row(
                            "tools",
                            &format!("Browse {status}"),
                            Action::Open(format!("/mcp {name} tools ")),
                        ));
                    }
                    if let Some(login) = login {
                        rows.push(login);
                        if matches!(monitor.auth, mcp::AuthState::Saved) {
                            rows.push(row(
                                "logout",
                                "Remove saved credentials",
                                auth(mcp::AuthAction::Logout),
                            ));
                        }
                    }
                    rows.push(row(
                        "reconnect",
                        "Restart connection",
                        manage(mcp::Action::Reconnect),
                    ));
                    rows.push(row(
                        "disable",
                        "Disable server",
                        manage(mcp::Action::Disable),
                    ));
                }
                rows.retain(|item| item.label.starts_with(rest));
            }
        } else {
            for (name, server) in &self.servers {
                if name.starts_with(argument) {
                    rows.push(row(
                        name,
                        if self.signing_in.as_ref() == Some(name) {
                            "waiting for browser"
                        } else {
                            server.status.as_deref().unwrap_or("connecting")
                        },
                        Action::Open(format!("/mcp {name} ")),
                    ));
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
    fn picker_argument(&self, command: Builtin) -> Option<&str> {
        self.command_prefix()
            .and_then(|line| line.split_once(char::is_whitespace))
            .filter(|(name, _)| *name == command.name())
            .map(|(_, argument)| argument.trim_start())
    }

    pub(super) fn in_picker(&self, command: Builtin) -> bool {
        self.picker_argument(command).is_some()
    }

    pub(super) fn refresh_picker(&mut self) {
        if !self.in_picker(Builtin::History) {
            self.picker.draft = None;
        }
        if self.in_picker(Builtin::Mcp) {
            if !self.picker.loaded {
                self.picker.load();
            }
        } else if self.picker.loaded {
            self.picker.loaded = false;
            self.picker.loads = JoinSet::new();
            self.picker.servers.clear();
        }
    }

    pub(super) fn history_matches(&self, query: &str) -> Vec<Completion> {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let query = query.to_lowercase();
        let mut rows = vec![];
        for (index, entry) in self.prompts() {
            let Entry::User {
                text, timestamp_ms, ..
            } = entry
            else {
                continue;
            };
            if !query.is_empty() && !text.to_lowercase().contains(&query) {
                continue;
            }
            let mut row = Completion::row(text, "", Action::Rewind(index));
            row.detail = Some(
                timestamp_ms
                    .map(|time| {
                        let seconds = now.saturating_sub(time) / 1000;
                        match seconds {
                            0..60 => "now".into(),
                            60..3600 => format!("{}m", seconds / 60),
                            3600..86400 => format!("{}h", seconds / 3600),
                            _ => format!("{}d", seconds / 86400),
                        }
                    })
                    .unwrap_or_default(),
            );
            rows.push(row);
        }
        if rows.is_empty() {
            rows.push(Completion::row(
                if query.is_empty() {
                    "No earlier prompts"
                } else {
                    "No matches"
                },
                "",
                Action::None,
            ));
        }
        rows
    }

    pub(super) fn close_picker(&mut self) -> bool {
        if self.in_picker(Builtin::History) {
            self.composer = self.picker.draft.take().unwrap_or_default();
        } else if let Some(argument) = self.picker_argument(Builtin::Mcp) {
            let parent = self.picker.selected(argument).map(|(name, _, rest)| {
                if rest.starts_with("tools ") {
                    format!("/mcp {name} ")
                } else {
                    "/mcp ".into()
                }
            });
            self.composer = Composer::default();
            if let Some(parent) = parent {
                self.composer.insert_str(parent);
            }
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
                let opens_options = Builtin::from_input(&text).is_some_and(Builtin::has_options);
                if opens_options || (key == KeyCode::Tab && accepts_arguments) {
                    text.push(' ');
                }
                self.composer = Composer::from_prompt(super::Prompt {
                    text,
                    images: Vec::new(),
                });
                if key == KeyCode::Enter && !opens_options {
                    self.submit()?;
                }
            }
            Action::Open(text) => {
                self.composer = Composer::default();
                self.composer.insert_str(text);
            }
            Action::Rewind(index) if key == KeyCode::Enter => {
                if self.status.is_working() {
                    self.flash =
                        Some("Wait for the current turn to finish before rewinding".into());
                } else {
                    self.commands
                        .send(Command::Rewind(index))
                        .context("The agent stopped")?;
                    self.close_picker();
                    self.status = Status::Working(Some("Rewinding"));
                }
            }
            Action::OpenAuthUrl if key == KeyCode::Enter => self.open_auth_url(),
            Action::CopyAuthUrl if key == KeyCode::Enter => {
                self.flash = Some(match self.picker.auth_url.as_deref() {
                    Some(url) => super::copy_to_clipboard(url),
                    None => "Preparing sign-in URL".into(),
                });
            }
            action @ (Action::Auth(..) | Action::Manage(..)) if key == KeyCode::Enter => {
                if self.status.is_working() {
                    self.flash = Some("Wait for the current turn to finish".into());
                } else {
                    let command = match action {
                        Action::Auth(name, mcp::AuthAction::Login) => {
                            self.picker.signing_in = Some(name.clone());
                            self.command_index = 0;
                            self.composer = Composer::default();
                            self.composer.insert_str(format!("/mcp {name} "));
                            self.commands
                                .send(Command::McpAuth(name, mcp::AuthAction::Login))
                                .context("The agent stopped")?;
                            return Ok(());
                        }
                        Action::Auth(name, action) => Command::McpAuth(name, action),
                        Action::Manage(name, action) => Command::Mcp(name, action),
                        _ => unreachable!(),
                    };
                    self.commands.send(command).context("The agent stopped")?;
                    self.close_picker();
                }
            }
            Action::Inspect(description) => self.flash = Some(description),
            _ => {}
        }
        Ok(())
    }
}
