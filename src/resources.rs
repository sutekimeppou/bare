use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use walkdir::WalkDir;

use crate::commands::Builtin;

const MAX_FILE_BYTES: u64 = 128 * 1024;

#[derive(Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    path: PathBuf,
    manual_only: bool,
}

#[derive(Deserialize)]
struct SkillHeader {
    name: Option<String>,
    description: String,
    #[serde(default, rename = "disable-model-invocation")]
    manual_only: bool,
}

#[derive(Default)]
pub struct Resources {
    instructions: Vec<(PathBuf, String)>,
    skills: BTreeMap<String, Skill>,
}

impl Resources {
    pub fn load(root: &Path, cwd: &Path) -> Self {
        let mut resources = Self::default();
        let mut seen = HashSet::new();
        let parents: Vec<_> = cwd.ancestors().collect();

        for directory in std::iter::once(root).chain(parents.iter().rev().copied()) {
            if let Some(file) = ["AGENTS.override.md", "AGENTS.md"]
                .into_iter()
                .map(|name| directory.join(name))
                .find(|path| path.is_file())
                && let Ok(path) = file.canonicalize()
                && seen.insert(path.clone())
                && let Ok(text) = read_text(&path)
            {
                resources.instructions.push((file, text));
            }
        }

        // A project skill closest to the session directory wins over higher scopes.
        for directory in parents {
            resources.load_skills(&directory.join(".agents/skills"));
            if directory.join(".git").exists() {
                break;
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            resources.load_skills(&PathBuf::from(home).join(".agents/skills"));
        }
        resources
    }

    fn load_skills(&mut self, directory: &Path) {
        for entry in WalkDir::new(directory)
            .follow_links(true)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                entry.depth() == 0 || (!name.starts_with('.') && name != "node_modules")
            })
            .filter_map(Result::ok)
        {
            if entry.file_name() == "SKILL.md"
                && entry.file_type().is_file()
                && let Some(skill) = Skill::load(entry.path())
            {
                self.skills.entry(skill.name.clone()).or_insert(skill);
            }
        }
    }

    pub fn skills(&self) -> impl Iterator<Item = &Skill> {
        self.skills.values()
    }

    pub fn append_instructions(&self, prompt: &mut String) {
        if !self.instructions.is_empty() {
            prompt.push_str("\n\nInstructions are listed from broadest to most specific. Instructions in Bare's home directory apply globally. Project files apply to their directory and descendants. Check for additional AGENTS.md files in subdirectories before working there.\n");
            for (path, text) in &self.instructions {
                let _ = write!(prompt, "\n# {}\n\n{}\n", path.display(), text.trim());
            }
        }

        let mut available = self.skills().filter(|skill| !skill.manual_only).peekable();
        if available.peek().is_some() {
            prompt.push_str("\n\nAvailable skills: when a skill matches the task, read its SKILL.md through Python before following it. Resolve its relative paths from the skill directory.\n");
            for skill in available {
                let _ = writeln!(
                    prompt,
                    "- {}: {} ({})",
                    skill.name,
                    skill.description,
                    skill.path.display()
                );
            }
        }
    }

    pub fn expand_skill(&self, text: &str) -> Result<Option<String>> {
        let (command, arguments) = text
            .trim_start()
            .split_once(char::is_whitespace)
            .unwrap_or((text.trim(), ""));
        let name = if let Some(name) = command.strip_prefix("/skill:") {
            ensure!(self.skills.contains_key(name), "Unknown skill: {name}");
            name
        } else if Builtin::from_input(command).is_some() {
            return Ok(None);
        } else if let Some(name) = command.strip_prefix('/') {
            name
        } else {
            return Ok(None);
        };
        let Some(skill) = self.skills.get(name) else {
            return Ok(None);
        };

        let text = read_text(&skill.path)?;
        let (_, body) = frontmatter(&text).context("Skill no longer has valid frontmatter")?;
        let directory = skill.path.parent().context("Skill has no directory")?;
        let arguments = arguments.trim();
        let mut prompt = format!(
            "Use the {} skill. Resolve relative paths from {}.\n\n{}",
            skill.name,
            directory.display(),
            body.trim()
        );
        if !arguments.is_empty() {
            let _ = write!(prompt, "\n\nMy request: {arguments}");
        }
        Ok(Some(prompt))
    }
}

impl Skill {
    fn load(path: &Path) -> Option<Self> {
        let text = read_text(path).ok()?;
        let (header, _) = frontmatter(&text)?;
        let header: SkillHeader = serde_yaml_ng::from_str(header).ok()?;
        let name = header
            .name
            .or_else(|| path.parent()?.file_name()?.to_str().map(str::to_owned))?;
        let description = header
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if name.is_empty()
            || name.len() > 64
            || name.split('-').any(str::is_empty)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || description.is_empty()
        {
            return None;
        }
        Some(Self {
            name,
            description,
            path: path.to_owned(),
            manual_only: header.manual_only,
        })
    }
}

fn read_text(path: &Path) -> Result<String> {
    let metadata =
        fs::metadata(path).with_context(|| format!("Could not read {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_FILE_BYTES,
        "Expected a Markdown file up to 128 KiB at {}",
        path.display()
    );
    let mut text = String::new();
    File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_FILE_BYTES,
        "{} exceeds 128 KiB",
        path.display()
    );
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let (opening, rest) = text.split_once('\n')?;
    if opening.trim_end() != "---" {
        return None;
    }
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}
