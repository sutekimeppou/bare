use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub enum TranscriptEdit {
    Loaded { before: usize, after: usize },
    Ignored(String),
    Restored { saved: bool, error: String },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Read(u64),
    Edit(u64),
    Search,
    Classify(u64),
    GitInspect,
    Git,
    Commit,
    Push,
    Shell,
    Failure,
}

pub const PROMPT_ID: &str = "_bare_prompt_id";

#[derive(Clone)]
pub struct Image {
    pub number: usize,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SavedImage {
    pub number: usize,
    pub id: Uuid,
}

impl SavedImage {
    #[must_use]
    pub fn path(&self, session: &Path) -> PathBuf {
        session.join("images").join(self.id.to_string())
    }
}

#[derive(Clone, Default)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
}

#[must_use]
pub fn marker(number: usize) -> String {
    format!("[Image #{number}]")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessagePhase {
    Commentary,
    FinalAnswer,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Model {
    #[serde(alias = "id")]
    pub slug: String,
    pub context_window: Option<u64>,
    pub supported_reasoning_levels: Option<Vec<ReasoningLevel>>,
    pub visibility: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ReasoningLevel {
    Name(String),
    Detail { effort: String },
}

impl ReasoningLevel {
    #[must_use]
    pub fn effort(&self) -> &str {
        match self {
            Self::Name(effort) | Self::Detail { effort } => effort,
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub input_tokens_details: Option<InputDetails>,
    pub output_tokens_details: Option<OutputDetails>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct InputDetails {
    pub cached_tokens: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct OutputDetails {
    pub reasoning_tokens: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        text: String,
        timestamp_ms: u64,
        prompt_id: Uuid,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<SavedImage>,
    },
    Assistant {
        text: String,
        commentary: bool,
        work_ms: u64,
    },
    Activity {
        summary: String,
        actions: Vec<Action>,
        detail: String,
        work_ms: u64,
        code: Option<String>,
        mcp_calls: BTreeMap<String, usize>,
        shell_count: Option<u64>,
        snapshot: Option<Uuid>,
    },
    TranscriptEdit {
        edit: TranscriptEdit,
    },
    Notice {
        text: String,
    },
    Rewind {
        keep: usize,
    },
}

pub struct Rewound {
    pub prompt_id: Uuid,
    pub draft: Prompt,
    pub rebuilt_context: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SessionInfo {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<Uuid>,
    #[serde(default)]
    pub fork_offset: u64,
    pub cwd: PathBuf,
    pub model: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_overrides: BTreeMap<String, String>,
}

pub struct SavedChat {
    pub info: SessionInfo,
    pub journal_bytes: u64,
    pub preview: Option<String>,
}

#[derive(Clone, Default)]
pub struct SessionUsage {
    pub model: String,
    pub last_input: u64,
    pub total_input: u64,
    pub total_output: u64,
    pub total_cached: u64,
    // Some responses have no cache breakdown.
    pub cache_reported_input: u64,
}

impl SessionUsage {
    pub fn clear_last(&mut self) {
        self.last_input = 0;
    }

    pub fn add(&mut self, model: &str, usage: &Usage) {
        model.clone_into(&mut self.model);
        self.total_input += usage.input_tokens;
        self.total_output += usage.output_tokens;
        if let Some(cached) = usage
            .input_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            && cached <= usage.input_tokens
        {
            self.cache_reported_input += usage.input_tokens;
            self.total_cached += cached;
        }
        self.last_input = usage.input_tokens;
    }
}

#[must_use]
pub fn percent(count: u64, total: u64) -> String {
    let total = u128::from(total.max(1));
    let tenths = (u128::from(count) * 1000 + total / 2) / total;
    format!("{}.{}", tenths / 10, tenths % 10)
}
