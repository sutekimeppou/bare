use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
pub mod mcp;
use mcp::{AuthAction, McpServerView};
pub enum ImageSource {
    File(PathBuf),
    Clipboard,
}

pub enum Paste {
    Image(Vec<u8>),
    Text(String),
}

pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum TranscriptEdit {
    Loaded { before: usize, after: usize },
    Ignored(String),
    Restored { saved: bool, error: String },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verbosity {
    Low,
    Medium,
    High,
}

#[derive(Clone, Default, Deserialize)]
pub struct ModelSettings {
    pub verbosity: Option<Verbosity>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_file: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub model_settings: BTreeMap<String, ModelSettings>,
    #[serde(default)]
    pub decision_models: DecisionModels,
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionModels {
    pub openai: Option<DecisionProvider>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionProvider {
    pub api_key_env: Option<String>,
    pub api_key_command: Option<Vec<String>>,
    pub models: Vec<String>,
}

#[derive(Clone, Deserialize)]
pub struct McpServer {
    #[serde(rename = "type")]
    pub transport: Option<String>,
    pub url: Option<String>,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub oauth: Option<McpOAuth>,
    pub timeout: Option<u64>,
    pub enabled: Option<bool>,
    pub description: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuth {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub callback_url: Option<String>,
    pub client_name: Option<String>,
    pub client_metadata_url: Option<String>,
    pub scope: Option<String>,
}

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
    Tasks,
}

impl Builtin {
    pub const ALL: [Self; 12] = [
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
        Self::Tasks,
    ];

    #[must_use]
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
            Self::Tasks => "/tasks",
        }
    }

    #[must_use]
    pub fn description(self) -> &'static str {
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
            Self::Tasks => "Inspect or stop background Python tasks",
            Self::Session => "Show session details and token totals",
        }
    }

    #[must_use]
    pub fn has_options(self) -> bool {
        matches!(
            self,
            Self::Model | Self::Effort | Self::Resume | Self::History | Self::Mcp
        )
    }

    #[must_use]
    pub fn from_input(input: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.name() == input)
    }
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

#[derive(Deserialize, Serialize)]
pub struct Model {
    #[serde(alias = "id")]
    pub slug: String,
    pub context_window: Option<u64>,
    pub supported_reasoning_levels: Option<Vec<ReasoningLevel>>,
    pub visibility: Option<String>,
}

#[derive(Deserialize, Serialize)]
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
    pub history: Vec<Entry>,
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

#[derive(Clone, Default)]
pub struct Steering {
    queue: Arc<Mutex<VecDeque<Prompt>>>,
    wake: Arc<tokio::sync::Notify>,
}

impl Steering {
    pub fn pending(&self) -> std::sync::MutexGuard<'_, VecDeque<Prompt>> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn push(&self, prompt: Prompt) {
        self.pending().push_back(prompt);
        self.wake.notify_one();
    }

    pub async fn ready(&self) {
        while self.pending().is_empty() {
            self.wake.notified().await;
        }
    }
}

pub struct BackgroundTask {
    pub id: u64,
    pub code: String,
    pub preview: Box<dyn Fn() -> String + Send + Sync>,
    pub cancel: tokio_util::sync::CancellationToken,
}

pub enum Command<C> {
    ListChats,
    LoadMcp,
    LoadRecallImages {
        request: Uuid,
        session: Uuid,
        images: Vec<SavedImage>,
    },
    AttachImage(Uuid, ImageSource),
    Send {
        prompt: Prompt,
        cancel: C,
        steering: Steering,
    },
    SetModel(String),
    SetEffort(String),
    Fork,
    SwitchChat(Option<Uuid>),
    Rewind(usize),
    Mcp(String, mcp::Action),
    McpAuth(String, AuthAction),
}

pub enum Event {
    Background(BackgroundTask),
    TaskFinished(u64),
    Chats(Result<(Vec<SavedChat>, usize), String>),
    RecallImages(Uuid, Result<Vec<Image>, String>),
    Attached(Uuid, Result<Paste, String>),
    Entry(Entry),
    Mcp(BTreeMap<String, McpServerView>),
    McpTools(String, u64, Result<Vec<(String, String)>, String>),
    McpAuth(Option<String>, String),
    McpAuthUrl(String),
    Models(Vec<Model>),
    MessageStarted(Option<MessagePhase>),
    Delta(String),
    ClearDraft,
    Status(Option<&'static str>),
    Usage(SessionUsage),
    EffortChanged(Option<String>),
    ModelChanged {
        model: String,
        effort: Option<String>,
    },
    SettingsError {
        model: bool,
        message: String,
    },
    MetricsError(String),
    Forked(Uuid),
    ChatResult(Box<Result<OpenedChat, String>>),
    Rewound(Rewound),
    Finished(Outcome),
}

pub struct OpenedChat {
    pub persisted: bool,
    pub info: SessionInfo,
    pub history: Vec<Entry>,
    pub usage: SessionUsage,
    pub effort: Option<String>,
    pub skills: Vec<SkillInfo>,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Done,
    Cancelled,
    Failed,
}

#[must_use]
pub fn percent(count: u64, total: u64) -> String {
    let total = u128::from(total.max(1));
    let tenths = (u128::from(count) * 1000 + total / 2) / total;
    format!("{}.{}", tenths / 10, tenths % 10)
}
