use super::{
    BTreeMap, Builtin, ChatScan, Command, Completion, Composer, Context, Cow, HashSet, KeyCode,
    KeyEvent, Model, Overlay, Prompt, ReasoningLevel, Result, Status, Uuid, View, picker,
};

pub(super) enum Matches<'a> {
    Items(Cow<'a, [Completion]>),
    History {
        count: usize,
        filtered: Option<&'a [usize]>,
    },
}

impl Matches<'_> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Items(items) => items.len(),
            Self::History { count, .. } => *count,
        }
    }

    pub(super) fn row(&self, view: &View, index: usize) -> Cow<'_, Completion> {
        match self {
            Self::Items(items) => Cow::Borrowed(&items[index]),
            Self::History { count, filtered } => {
                let prompt = count - 1 - index;
                Cow::Owned(view.history_row(filtered.map_or(prompt, |matches| matches[prompt])))
            }
        }
    }
}

impl View {
    pub(super) fn finish_saved_chats(&mut self, result: Result<ChatScan>) {
        let (chats, skipped) = match result {
            Ok(result) => result,
            Err(error) => {
                self.flash = Some(format!("Could not list saved chats: {error:#}"));
                self.saved_chats = Some(Vec::new());
                return;
            }
        };
        if skipped != 0 {
            self.flash = Some(format!("Skipped {skipped} unreadable saved chat(s)"));
        } else if self.flash.is_none() && chats.iter().all(|chat| chat.info.id == self.info.id) {
            self.flash = Some("No other saved chats".into());
        }
        self.saved_chats = Some(chats);
        self.refresh_resume_results();
    }

    pub(super) fn refresh_resume_results(&mut self) {
        self.resume_results = self
            .resume_argument()
            .map_or_else(Vec::new, |argument| self.resume_matches(argument));
    }

    pub(super) fn command_prefix(&self) -> Option<&str> {
        let [line] = self.composer.lines() else {
            return None;
        };
        if !line.starts_with('/') {
            return None;
        }
        if let Some((name, argument)) = line.split_once(char::is_whitespace) {
            return Builtin::from_input(name)
                .filter(|command| {
                    matches!(command, Builtin::History | Builtin::Mcp)
                        || (command.has_options()
                            && !argument.trim_start().contains(char::is_whitespace))
                })
                .map(|_| line.as_str());
        }
        Some(line)
    }

    pub(super) fn resume_argument(&self) -> Option<&str> {
        let (name, argument) = self.command_prefix()?.split_once(char::is_whitespace)?;
        (name == Builtin::Resume.name()).then(|| argument.trim_start())
    }

    fn resume_matches(&self, argument: &str) -> Vec<Completion> {
        let exact = Uuid::parse_str(argument).ok();
        let argument = argument.to_lowercase();
        let saved = self.saved_chats.as_deref().unwrap_or_default();
        let show_parent = argument.is_empty()
            && saved
                .iter()
                .any(|chat| chat.info.forked_from == Some(self.info.id));
        let chats = saved
            .iter()
            .filter(|chat| chat.info.id != self.info.id || show_parent)
            .filter(|chat| {
                !argument.is_empty() || chat.journal_bytes > 0 || chat.info.id == self.info.id
            })
            .filter_map(|chat| {
                let id = chat.info.id.to_string();
                let cwd = chat.info.cwd.to_string_lossy();
                let preview = chat.preview.as_deref().unwrap_or_default();
                let matches = match exact {
                    Some(exact) => exact == chat.info.id,
                    None => {
                        id.starts_with(&argument)
                            || cwd.to_lowercase().contains(&argument)
                            || preview.to_lowercase().contains(&argument)
                    }
                };
                if !matches {
                    return None;
                }

                let mut label = preview.to_owned();
                label.retain(|ch| !ch.is_control());
                if label.trim().is_empty() {
                    label = format!("Untitled ({})", &id[..8]);
                }

                if chat.info.id == self.info.id {
                    label.push_str(" (current)");
                }
                Some((
                    chat.info.id,
                    chat.info.forked_from,
                    Completion {
                        label,
                        description: String::new(),
                        detail: Some(file_size(chat.journal_bytes)),
                        action: picker::Action::Complete(format!("/resume {id}"), false),
                    },
                ))
            })
            .collect();
        group_forks(chats)
    }

    pub(super) fn current_model(&self) -> Option<&Model> {
        self.models
            .iter()
            .find(|model| model.slug == self.info.model)
    }

    pub(super) fn selected_effort(&self) -> &str {
        self.pending_efforts
            .back()
            .map(String::as_str)
            .or(self.effort.as_deref())
            .unwrap_or("auto")
    }

    fn effort_options(&self) -> Vec<&str> {
        let current = self.selected_effort();
        let mut options = vec!["auto"];
        let model = self.current_model();
        match model.and_then(|model| model.supported_reasoning_levels.as_deref()) {
            Some(levels) => options.extend(levels.iter().map(ReasoningLevel::effort)),
            None => options.extend(["none", "minimal", "low", "medium", "high", "xhigh"]),
        }
        if !options.contains(&current) {
            options.push(current);
        }
        options
    }

    pub(super) fn command_matches(&self) -> Matches<'_> {
        let Some(prefix) = self
            .command_prefix()
            .filter(|_| !self.command_menu_hidden && self.overlay.is_none())
        else {
            return Matches::Items(Cow::Borrowed(&[]));
        };

        if let Some((name, argument)) = prefix.split_once(char::is_whitespace) {
            let argument = argument.trim_start();
            let mut options = match Builtin::from_input(name) {
                Some(Builtin::History) => return self.history_matches(argument),
                Some(Builtin::Mcp) => {
                    return Matches::Items(Cow::Owned(self.picker.mcp_matches(argument)));
                }
                Some(Builtin::Resume) => {
                    return Matches::Items(Cow::Borrowed(&self.resume_results));
                }
                Some(Builtin::Model) => {
                    let mut models = vec![(self.info.model.as_str(), "Current model")];
                    models.extend(
                        self.models
                            .iter()
                            .filter(|model| model.slug != self.info.model)
                            .map(|model| (model.slug.as_str(), "Set model")),
                    );
                    models
                }
                Some(Builtin::Effort) => self
                    .effort_options()
                    .into_iter()
                    .map(|effort| {
                        let description = if effort == self.selected_effort() {
                            "Current effort"
                        } else if effort == "auto" {
                            "Use model default"
                        } else {
                            "Set reasoning effort"
                        };
                        (effort, description)
                    })
                    .collect(),
                _ => return Matches::Items(Cow::Borrowed(&[])),
            };
            options.retain(|(value, _)| value.starts_with(argument));
            options.sort_by_key(|(value, _)| *value != argument);
            return Matches::Items(Cow::Owned(
                options
                    .into_iter()
                    .map(|(value, description)| Completion {
                        label: value.to_owned(),
                        description: description.into(),
                        detail: None,
                        action: picker::Action::Complete(format!("{name} {value}"), false),
                    })
                    .collect(),
            ));
        }

        Matches::Items(Cow::Owned(
            self.command_items
                .iter()
                .filter_map(|item| {
                    let name = item.matching_name(prefix)?;
                    Some(Completion {
                        label: name.clone(),
                        description: item.description.clone(),
                        detail: None,
                        action: picker::Action::Complete(name, item.accepts_arguments()),
                    })
                })
                .collect(),
        ))
    }

    pub(super) fn command_key(&mut self, key: KeyEvent) -> Result<bool> {
        if !key.modifiers.is_empty()
            || !matches!(
                key.code,
                KeyCode::Esc | KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter
            )
        {
            return Ok(false);
        }
        if key.code == KeyCode::Esc && self.close_picker() {
            return Ok(true);
        }
        let matches = self.command_matches();
        let count = matches.len();
        if count == 0 {
            return Ok(false);
        }
        let selected = self.command_index.min(count - 1);

        match key.code {
            KeyCode::Esc => self.command_menu_hidden = true,
            KeyCode::Up => self.command_index = (selected + count - 1) % count,
            KeyCode::Down => self.command_index = (selected + 1) % count,
            KeyCode::Tab | KeyCode::Enter => {
                let action = matches.row(self, selected).action.clone();
                self.pick(action, key.code)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn submit(&mut self) -> Result<()> {
        // Steering would send to the original chat if the rewind fails.
        if self.pending_rewind.is_some() {
            self.flash = Some("Wait for the rewind to finish before sending".into());
            return Ok(());
        }
        if self.image_request.is_some() {
            self.flash = Some("Loading attachments…".into());
            return Ok(());
        }
        let mut prompt = self.composer.prompt();
        self.flash = None;
        let text = super::composer::trim_blank_lines(&prompt.text);
        if text.is_empty() {
            return Ok(());
        }
        if text.len() != prompt.text.len() {
            let trimmed = text.to_owned();
            prompt.text = trimmed;
        }

        let text = prompt.text.trim();
        let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        if let Some(command) = Builtin::from_input(name).filter(|command| command.has_options()) {
            let argument = argument.trim();
            if argument.is_empty() && prompt.images.is_empty() {
                self.composer = Composer::from_prompt(Prompt {
                    text: format!("{name} "),
                    images: Vec::new(),
                });
                self.command_menu_hidden = false;
                self.command_index = 0;
            } else if matches!(command, Builtin::History | Builtin::Mcp) {
                self.command_menu_hidden = false;
            } else if !prompt.images.is_empty() || argument.contains(char::is_whitespace) {
                self.flash = Some(format!("{name} takes one argument"));
            } else if command == Builtin::Resume {
                self.switch_chat(Some(argument))?;
            } else if self.model_pending || !self.pending_efforts.is_empty() {
                self.flash = Some("Wait for the pending settings change".into());
            } else {
                self.change_settings(command, argument)?;
            }
            return Ok(());
        }

        match Builtin::from_input(text) {
            Some(Builtin::Copy) => self.copy_last_message(),
            Some(Builtin::New) => return self.switch_chat(None),
            Some(Builtin::Fork) if self.status.is_working() => {
                self.flash = Some("Wait for the current turn to finish before forking".into());
                return Ok(());
            }
            Some(Builtin::Fork) => {
                self.commands
                    .send(Command::Fork)
                    .context("The agent stopped")?;
                self.status = Status::Working(Some("Forking"));
            }
            Some(Builtin::Tasks) => self.overlay = Some(Overlay::Tasks(0)),
            Some(Builtin::Session) => self.overlay = Some(Overlay::Session),
            Some(Builtin::Help) => self.overlay = Some(Overlay::Help),
            Some(Builtin::Latest) => self.jump_latest(),
            _ if self.status.is_working() => {
                self.steering.push(prompt);
            }
            _ => self.send(prompt)?,
        }
        self.clear_composer();
        Ok(())
    }

    fn switch_chat(&mut self, argument: Option<&str>) -> Result<()> {
        if self.status.is_working() {
            self.flash = Some("Wait for the current turn to finish before switching chats".into());
            return Ok(());
        }
        if self.model_pending || !self.pending_efforts.is_empty() {
            self.flash = Some("Wait for the pending settings change".into());
            return Ok(());
        }
        let Ok(id) = argument.map(Uuid::parse_str).transpose() else {
            self.flash = Some("No saved chat matches".into());
            return Ok(());
        };
        self.clear_composer();
        if id == Some(self.info.id) {
            return Ok(());
        }

        self.commands
            .send(Command::SwitchChat(id))
            .context("The agent stopped")?;
        self.switching_chat = true;
        self.status = Status::Working(Some(if id.is_some() {
            "Resuming"
        } else {
            "Starting chat"
        }));
        Ok(())
    }

    fn change_settings(&mut self, builtin: Builtin, argument: &str) -> Result<()> {
        match builtin {
            Builtin::Model => {
                self.commands
                    .send(Command::SetModel(argument.to_owned()))
                    .context("The agent stopped")?;
                self.model_pending = true;
                if self.status.is_working() {
                    self.flash = Some("Model change pending until this turn finishes".into());
                }
            }
            Builtin::Effort if self.effort_options().contains(&argument) => {
                self.set_effort(argument.to_owned())?;
            }
            Builtin::Effort => {
                self.flash = Some(format!("Unknown effort: {argument}"));
                return Ok(());
            }
            _ => unreachable!(),
        }
        self.clear_composer();
        Ok(())
    }

    pub(super) fn cycle_effort(&mut self) -> Result<()> {
        if self.model_pending {
            self.flash = Some("Wait for the pending model change".into());
            return Ok(());
        }

        let current = self.selected_effort();
        let options = self.effort_options();
        let next = options
            .iter()
            .position(|effort| *effort == current)
            .map_or(0, |index| (index + 1) % options.len());
        if options[next] != current {
            self.set_effort(options[next].to_owned())?;
        }
        Ok(())
    }

    fn set_effort(&mut self, effort: String) -> Result<()> {
        self.commands
            .send(Command::SetEffort(effort.clone()))
            .context("The agent stopped")?;
        self.pending_efforts.push_back(effort);
        self.flash = None;
        Ok(())
    }
}
#[expect(
    clippy::cast_precision_loss,
    reason = "Only one decimal digit displayed"
)]
fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut size = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        size /= 1024.0;
        if size < 1024.0 || unit == "EiB" {
            return format!("{size:.1} {unit}");
        }
    }
    unreachable!()
}

fn group_forks(chats: Vec<(Uuid, Option<Uuid>, Completion)>) -> Vec<Completion> {
    let parents: BTreeMap<_, _> = chats.iter().map(|(id, parent, _)| (*id, *parent)).collect();
    let mut seen = HashSet::new();
    let mut children: BTreeMap<Option<Uuid>, Vec<Uuid>> = BTreeMap::new();
    let mut rows = BTreeMap::new();
    for (id, _, row) in chats {
        rows.insert(id, row);
        let mut node = id;
        let mut path = HashSet::new();
        while seen.insert(node) {
            path.insert(node);
            let parent = parents[&node].filter(|p| parents.contains_key(p) && !path.contains(p));
            children.entry(parent).or_default().push(node);
            let Some(p) = parent else { break };
            node = p;
        }
    }
    let mut result = Vec::with_capacity(rows.len());
    let mut stack = Vec::new();
    let mut next = (None, String::new());
    loop {
        let (parent, prefix) = next;
        if let Some(ids) = children.remove(&parent) {
            let last = ids.len() - 1;
            for (i, id) in ids.into_iter().enumerate().rev() {
                stack.push((id, prefix.clone(), parent.is_some(), i == last));
            }
        }
        let Some((id, mut prefix, is_fork, last)) = stack.pop() else {
            break;
        };
        let mut row = rows.remove(&id).expect("each fork traversed once");
        if is_fork {
            let branch = if last { '└' } else { '├' };
            row.label = format!("{prefix}{branch}─{}", row.label);
            prefix.push_str(if last { "  " } else { "│ " });
        }
        result.push(row);
        next = (Some(id), prefix);
    }
    result
}
