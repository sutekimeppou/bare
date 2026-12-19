use crate::resources::Skill;

const BUILTINS: &[(&str, &str)] = &[
    ("/copy", "Copy the last assistant message to the clipboard"),
    ("/fork", "Copy this chat into a new session"),
    ("/help", "Show keyboard shortcuts"),
    ("/history", "Rewind the chat and edit an earlier prompt"),
    ("/latest", "Jump to the latest turn"),
    ("/mcp", "Manage MCP servers and tools"),
    ("/model", "Change model for this chat"),
    ("/effort", "Change reasoning effort for this model"),
    ("/new", "Start a new chat"),
    ("/resume", "Resume a saved chat"),
    ("/tasks", "Inspect or stop background Python tasks"),
    ("/session", "Show session details and token totals"),
];

pub fn builtin(name: &str) -> bool {
    BUILTINS.iter().any(|&(command, _)| name == command)
}

pub fn has_options(name: &str) -> bool {
    matches!(name, "/model" | "/effort" | "/resume" | "/history" | "/mcp")
}

pub struct CommandItem {
    pub name: String,
    pub description: String,
    skill: Option<String>,
}

pub fn menu_items<'a>(skills: impl Iterator<Item = &'a Skill>) -> Vec<CommandItem> {
    let mut items: Vec<_> = BUILTINS
        .iter()
        .map(|&(name, description)| CommandItem {
            name: name.into(),
            description: description.into(),
            skill: None,
        })
        .collect();

    items.extend(skills.map(|skill| {
        let alias = format!("/{}", skill.name);
        CommandItem {
            name: if builtin(&alias) {
                format!("/skill:{}", skill.name)
            } else {
                alias
            },
            description: format!("{} (skill)", skill.description),
            skill: Some(skill.name.clone()),
        }
    }));
    items.sort_by(|left, right| left.name.cmp(&right.name));
    items
}

impl CommandItem {
    pub fn name_width(&self) -> usize {
        self.skill.as_ref().map_or(self.name.len(), |skill| {
            self.name.len().max("/skill:".len() + skill.len())
        })
    }

    pub fn matching_name(&self, prefix: &str) -> Option<String> {
        if let (Some(prefix), Some(skill)) = (prefix.strip_prefix("/skill:"), &self.skill)
            && skill.starts_with(prefix)
        {
            return Some(format!("/skill:{skill}"));
        }
        self.name.starts_with(prefix).then(|| self.name.clone())
    }

    pub fn accepts_arguments(&self) -> bool {
        self.skill.is_some() || has_options(&self.name)
    }
}
