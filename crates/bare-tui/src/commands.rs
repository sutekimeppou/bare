pub use bare_proto::Builtin;
use bare_proto::SkillInfo as Skill;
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
