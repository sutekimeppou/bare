use std::collections::BTreeMap;
use std::time::SystemTime;

use anyhow::{Context, Result};
use crossterm::event::KeyCode;

use super::{
    Builtin, Command, Completion, Composer, Cow, Entry, View, menu::Matches, prompt_preview,
};
use bare_proto::mcp;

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
    pub monitors: BTreeMap<String, mcp::McpServerView>,
    pub servers: BTreeMap<String, Server>,
    filtered_prompts: Vec<usize>,
    loaded: bool,
}

impl Picker {
    pub(super) fn load(&mut self) {
        self.loaded = true;
        self.servers.clear();
        for name in self.monitors.keys() {
            self.servers.insert(
                name.clone(),
                Server {
                    status: None,
                    tools: vec![],
                },
            );
        }
    }

    pub(super) fn tools(
        &mut self,
        name: String,
        generation: u64,
        result: Result<Vec<(String, String)>, String>,
    ) {
        if self
            .monitors
            .get(&name)
            .is_none_or(|v| v.generation != generation)
        {
            return;
        }
        let server = match result {
            Ok(tools) => Server {
                status: Some(format!(
                    "{} tool{}",
                    tools.len(),
                    if tools.len() == 1 { "" } else { "s" }
                )),
                tools: tools
                    .into_iter()
                    .map(|(name, d)| (name, prompt_preview(&d, 512)))
                    .collect(),
            },
            Err(status) => Server {
                status: Some(status),
                tools: vec![],
            },
        };
        self.servers.insert(name, server);
    }

    fn selected<'a>(&self, argument: &'a str) -> Option<(&str, &Server, &'a str)> {
        self.servers.iter().find_map(|(name, server)| {
            let rest = argument.strip_prefix(name)?.strip_prefix(' ')?;
            Some((name.as_str(), server, rest))
        })
    }

    fn login_actions(name: &str, rest: &str) -> Vec<Completion> {
        let row = Completion::row;
        let mut rows = vec![];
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
        rows
    }

    pub(super) fn mcp_matches(&self, argument: &str) -> Vec<Completion> {
        let row = Completion::row;
        let mut rows = Vec::new();
        if let Some((name, server, rest)) = self.selected(argument) {
            if self.signing_in.as_deref() == Some(name) {
                return Self::login_actions(name, rest);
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
        self.refresh_history();
        if !self.in_picker(Builtin::History) {
            self.picker.draft = None;
        }
        if self.in_picker(Builtin::Mcp) {
            if !self.picker.loaded {
                self.picker.loaded = true;
                let _ = self.commands.send(Command::LoadMcp);
            }
        } else if self.picker.loaded {
            self.picker.loaded = false;

            self.picker.servers.clear();
        }
    }

    pub(super) fn refresh_history(&mut self) {
        self.picker.filtered_prompts.clear();
        let Some(query) = self
            .picker_argument(Builtin::History)
            .filter(|q| !q.is_empty())
        else {
            return;
        };
        let query = query.to_lowercase();
        for (prompt, position) in self.prompt_entries.iter().enumerate() {
            if let Entry::User { text, .. } = &self.history[position.entry]
                && text.to_lowercase().contains(&query)
            {
                self.picker.filtered_prompts.push(prompt);
            }
        }
    }

    pub(super) fn history_matches(&self, query: &str) -> Matches<'_> {
        let filtered = (!query.is_empty()).then_some(self.picker.filtered_prompts.as_slice());
        let count = filtered.map_or(self.prompt_entries.len(), <[usize]>::len);
        if count == 0 {
            let label = if query.is_empty() {
                "No earlier prompts"
            } else {
                "No matches"
            };
            return Matches::Items(Cow::Owned(vec![Completion::row(label, "", Action::None)]));
        }
        Matches::History { count, filtered }
    }

    pub(super) fn history_row(&self, prompt: usize) -> Completion {
        let Entry::User {
            text, timestamp_ms, ..
        } = &self.history[self.prompt_entries[prompt].entry]
        else {
            unreachable!("prompt positions only reference user entries");
        };
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        let mut row = Completion::row(text, "", Action::Rewind(prompt));
        let seconds = now.saturating_sub(*timestamp_ms) / 1000;
        row.detail = Some(match seconds {
            0..60 => "now".into(),
            60..3600 => format!("{}m", seconds / 60),
            3600..86400 => format!("{}h", seconds / 3600),
            _ => format!("{}d", seconds / 86400),
        });
        row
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
