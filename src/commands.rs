use crate::resources::Skill;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Copy,
    Fork,
    Help,
    History,
    Latest,
    Mcp,
    Model,
    Effort,
    New,
    Resume,
    Session,
}

impl Builtin {
    const ALL: [Self; 11] = [
        Self::Copy,
        Self::Fork,
        Self::Help,
        Self::History,
        Self::Latest,
        Self::Mcp,
        Self::Model,
        Self::Effort,
        Self::New,
        Self::Resume,
        Self::Session,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Copy => "/copy",
            Self::Fork => "/fork",
            Self::Help => "/help",
            Self::History => "/history",
            Self::Latest => "/latest",
            Self::Mcp => "/mcp",
            Self::Model => "/model",
            Self::Effort => "/effort",
            Self::New => "/new",
            Self::Resume => "/resume",
            Self::Session => "/session",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Copy => "Copy the last assistant message to the clipboard",
            Self::Fork => "Copy this chat into a new session",
            Self::Help => "Show keyboard shortcuts",
            Self::History => "Rewind the chat and edit an earlier prompt",
            Self::Latest => "Jump to the latest turn",
            Self::Mcp => "Manage MCP servers and tools",
            Self::Model => "Change model for this chat",
            Self::Effort => "Change reasoning effort for this model",
            Self::New => "Start a new chat",
            Self::Resume => "Resume a saved chat",
            Self::Session => "Show session details and token totals",
        }
    }

    pub fn has_options(self) -> bool {
        matches!(
            self,
            Self::Model | Self::Effort | Self::Resume | Self::History | Self::Mcp
        )
    }

    pub fn from_input(input: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.name() == input)
    }
}

pub struct CommandItem {
    pub name: String,
    pub description: String,
    skill: Option<String>,
}

pub fn menu_items(skills: Vec<Skill>) -> Vec<CommandItem> {
    let mut items: Vec<_> = Builtin::ALL
        .into_iter()
        .map(|command| CommandItem {
            name: command.name().to_owned(),
            description: command.description().to_owned(),
            skill: None,
        })
        .collect();

    items.extend(skills.into_iter().map(|skill| {
        let alias = format!("/{}", skill.name);
        CommandItem {
            name: if Builtin::from_input(&alias).is_some() {
                format!("/skill:{}", skill.name)
            } else {
                alias
            },
            description: format!("{} (skill)", skill.description),
            skill: Some(skill.name),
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
        self.skill.is_some() || Builtin::from_input(&self.name).is_some_and(Builtin::has_options)
    }
}
