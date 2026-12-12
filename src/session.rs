use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::{Image, PROMPT_ID, Prompt, SavedImage, read_file};
use crate::config::{Config, ModelSettings};
use crate::openai::{PROVIDER, Usage};

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<SavedImage>,
    },
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        commentary: bool,
        #[serde(default)]
        work_ms: u64,
    },
    Activity {
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        actions: Vec<crate::activity::Action>,
        detail: String,
        #[serde(default)]
        work_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        mcp_calls: BTreeMap<String, usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        python_store: Option<String>,
    },
    Notice {
        text: String,
    },
    Rewind {
        keep: usize,
    },
}

#[derive(Deserialize)]
struct PendingRewind {
    keep: usize,
    items: Vec<Value>,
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

impl SessionInfo {
    pub fn settings(&self, config: &Config) -> ModelSettings {
        let mut settings = config.model_settings(PROVIDER, &self.model);
        if let Some(effort) = self.effort_overrides.get(&self.model) {
            settings.reasoning_effort = (effort != "auto").then(|| effort.clone());
        }
        settings
    }
}

pub struct SavedChat {
    pub info: SessionInfo,
    pub journal_bytes: u64,
    pub preview: Option<String>,
}

pub struct Session {
    pub info: SessionInfo,
    dir: PathBuf,
    // Rewinds append records too, so the byte offset identifies this tab's immutable prefix.
    journal_bytes: u64,
    writer: Option<File>,
}

impl Session {
    pub fn create(root: &Path, cwd: PathBuf, model: String) -> Result<Self> {
        let info = SessionInfo {
            id: Uuid::new_v4(),
            forked_from: None,
            fork_offset: 0,
            cwd,
            model,
            effort_overrides: BTreeMap::new(),
        };
        let dir = root.join("sessions").join(info.id.to_string());
        fs::create_dir_all(&dir)?;

        let session = Self::lock(dir, info)?;
        write_json(&session.dir.join("session.json"), &session.info)?;
        ModelContext::empty(&session.dir).save()?;
        Ok(session)
    }

    pub fn open(root: &Path, id: Uuid, model: Option<String>) -> Result<Self> {
        let dir = root.join("sessions").join(id.to_string());
        let writer =
            Self::try_writer(&dir)?.context("Chat is busy. Retry after the current turn.")?;
        let info = read_json(&dir.join("session.json"))
            .with_context(|| format!("Could not open session {id}"))?;
        let mut session = Self {
            info,
            dir,
            writer: Some(writer),
            journal_bytes: 0,
        };
        let repaired = session.repair_tail::<Entry>("journal.jsonl")?;
        session.repair_tail::<Metric>("metrics.jsonl")?;
        session.journal_bytes = session.journal_len()?;
        session.recover_rewind()?;
        if repaired {
            session.record(&Entry::Notice {
                text: "Recovered the chat after discarding an incomplete journal entry.".into(),
            })?;
        }

        if let Some(model) = model {
            let mut info = session.info.clone();
            info.model = model;
            session.update_info(info)?;
        }
        Ok(session)
    }

    pub fn update_info(&mut self, info: SessionInfo) -> Result<()> {
        if self.begin_write()? {
            write_json(&self.dir.join("session.json"), &info)?;
        }
        self.info = info;
        Ok(())
    }

    fn lock(dir: PathBuf, info: SessionInfo) -> Result<Self> {
        let writer = Self::try_writer(&dir)?.context("New session is already in use")?;
        Ok(Self {
            info,
            dir,
            writer: Some(writer),
            journal_bytes: 0,
        })
    }

    fn try_writer(dir: &Path) -> Result<Option<File>> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("session.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error).context("Could not lock session"),
        }
    }

    fn journal_len(&self) -> Result<u64> {
        match fs::metadata(self.dir.join("journal.jsonl")) {
            Ok(metadata) => Ok(metadata.len()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(err) => Err(err.into()),
        }
    }

    // A newer suffix belongs to another tab. Never load it into this tab's context.
    pub fn begin_write(&mut self) -> Result<bool> {
        if self.writer.is_some() {
            return Ok(true);
        }
        let writer = Self::try_writer(&self.dir)?;
        let len = self.journal_len()?;
        ensure!(len >= self.journal_bytes, "Session journal was truncated");
        if len != self.journal_bytes {
            return Ok(false);
        }
        self.writer = Some(writer.context("Chat is busy. Retry shortly.")?);
        Ok(true)
    }

    pub fn is_writing(&self) -> bool {
        self.writer.is_some()
    }

    pub fn release(&mut self) {
        self.writer = None;
    }

    pub fn list(root: &Path) -> Result<Vec<SessionInfo>> {
        let mut sessions = Self::session_files(root)?.collect::<Result<Vec<_>>>()?;
        sessions.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
        Ok(sessions.into_iter().map(|(_, _, info)| info).collect())
    }

    fn session_files(
        root: &Path,
    ) -> Result<impl Iterator<Item = Result<(SystemTime, PathBuf, SessionInfo)>>> {
        let dirs = match fs::read_dir(root.join("sessions")) {
            Ok(dirs) => Some(dirs),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };

        Ok(dirs.into_iter().flatten().filter_map(|entry| {
            entry
                .map_err(anyhow::Error::from)
                .and_then(Self::session_file)
                .transpose()
        }))
    }

    fn session_file(entry: fs::DirEntry) -> Result<Option<(SystemTime, PathBuf, SessionInfo)>> {
        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_symlink() {
            return Ok(None);
        }

        let dir = entry.path();
        let path = dir.join("session.json");
        let metadata = match path.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Could not stat {}", path.display()));
            }
        };
        Ok(Some((metadata.modified()?, dir, read_json(&path)?)))
    }

    pub fn saved_chats(root: &Path) -> Result<(Vec<SavedChat>, usize)> {
        let mut chats = Vec::new();
        let mut skipped = 0;
        for session in Self::session_files(root)? {
            match session.and_then(Self::saved_chat) {
                Ok(chat) => chats.push(chat),
                Err(_) => skipped += 1,
            }
        }
        chats.sort_by_key(|(modified, chat)| (std::cmp::Reverse(*modified), chat.info.id));
        Ok((chats.into_iter().map(|(_, chat)| chat).collect(), skipped))
    }

    fn saved_chat(
        (modified, dir, info): (SystemTime, PathBuf, SessionInfo),
    ) -> Result<(SystemTime, SavedChat)> {
        let (modified, journal_bytes, preview) = match File::open(dir.join("journal.jsonl")) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                file.seek(SeekFrom::Start(info.fork_offset))?;
                // A missing preview shouldn't require replaying a long journal.
                let preview = BufReader::new(file.take(256 * 1024))
                    .lines()
                    .map_while(std::result::Result::ok)
                    .filter_map(|line| match serde_json::from_str(&line).ok()? {
                        Entry::User { text, .. } => text
                            .lines()
                            .find(|line| !line.trim().is_empty())
                            .map(|line| line.trim().chars().take(160).collect()),
                        _ => None,
                    })
                    .next();
                (modified.max(metadata.modified()?), metadata.len(), preview)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (modified, 0, None),
            Err(err) => return Err(err.into()),
        };
        Ok((
            modified,
            SavedChat {
                info,
                journal_bytes,
                preview,
            },
        ))
    }

    fn repair_tail<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<bool> {
        let path = self.dir.join(name);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(false);
        }
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last == *b"\n" {
            return Ok(false);
        }

        // Only an interrupted append needs a scan. Never skip malformed complete records.
        file.rewind()?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut offset = 0;
        loop {
            line.clear();
            let count = reader.read_until(b'\n', &mut line)?;
            if !line.ends_with(b"\n") {
                break;
            }
            offset += count as u64;
        }

        let mut file = OpenOptions::new().append(true).open(&path)?;
        if serde_json::from_slice::<T>(&line).is_ok() {
            file.write_all(b"\n")?;
            Ok(false)
        } else {
            file.set_len(offset)?;
            Ok(true)
        }
    }

    pub fn history(&self) -> Result<Vec<Entry>> {
        let file = match File::open(self.dir.join("journal.jsonl")) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };

        let mut entries = Vec::new();
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let entry = serde_json::from_str(&line?)
                .with_context(|| format!("Invalid session journal entry on line {}", index + 1))?;
            match entry {
                Entry::Rewind { keep } => {
                    ensure!(keep <= entries.len(), "Invalid rewind in session history");
                    entries.truncate(keep);
                }
                entry => entries.push(entry),
            }
        }
        Ok(entries)
    }

    pub fn record(&mut self, entry: &Entry) -> Result<()> {
        self.journal_bytes = self.append_line("journal.jsonl", entry)?;
        Ok(())
    }

    pub fn metric(&self, event: &Value) -> Result<()> {
        self.append_line("metrics.jsonl", event)?;
        Ok(())
    }

    fn append_line(&self, name: &str, entry: &impl Serialize) -> Result<u64> {
        ensure!(
            self.writer.is_some(),
            "Cannot append without session ownership"
        );
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(name))?;
        let start = file.metadata()?.len();
        if let Err(error) = file.write_all(&line) {
            file.set_len(start)
                .context("Could not undo a partial journal append")?;
            return Err(error.into());
        }
        Ok(start + line.len() as u64)
    }

    pub fn save_image(&self, image: &Image) -> Result<SavedImage> {
        let saved = SavedImage {
            number: image.number,
            id: Uuid::new_v4(),
        };
        let path = saved.path(&self.dir);
        fs::create_dir_all(path.parent().context("Invalid image directory")?)?;
        fs::write(path, &image.bytes)?;
        Ok(saved)
    }

    pub fn usage(&self) -> Result<SessionUsage> {
        let mut totals = SessionUsage::default();
        let path = self.dir.join("metrics.jsonl");
        if path.try_exists()? {
            for line in BufReader::new(File::open(path)?).lines() {
                match serde_json::from_str::<Metric>(&line?)? {
                    Metric::ModelCall {
                        model,
                        usage: Some(usage),
                        tier,
                    } => totals.add(&model, usage, tier),
                    Metric::Rewind => totals.clear_last(),
                    _ => {}
                }
            }
        }

        Ok(totals)
    }

    pub fn context(&self) -> Result<ModelContext> {
        ModelContext::open(&self.dir)
    }

    pub fn rewind(
        &mut self,
        index: usize,
        context: &mut ModelContext,
        usage: &mut SessionUsage,
    ) -> Result<Rewound> {
        let mut history = self.history()?;
        let Some(Entry::User {
            text,
            images,
            prompt_id,
            ..
        }) = history.get(index)
        else {
            anyhow::bail!("This prompt is no longer in the chat");
        };
        let draft = self.restore_prompt(text, images)?;

        let saved_prefix = if let Some(id) = prompt_id {
            let id = id.to_string();
            context
                .items()
                .iter()
                .position(|item| item["role"] == "user" && item[PROMPT_ID] == id)
                .map(|cut| &context.items()[..cut])
                .filter(|prefix| validate(prefix).is_ok())
        } else {
            transcript_prefix(&history[..=index], context.items())
        };
        let (items, rebuilt_context) = match saved_prefix {
            Some(items) => (items.to_vec(), false),
            None => (self.rebuild_context(&history[..index])?, true),
        };

        self.finish_rewind(index, items, context, usage)?;
        history.truncate(index);
        Ok(Rewound {
            history,
            draft,
            rebuilt_context,
        })
    }

    fn restore_prompt(&self, text: &str, images: &[SavedImage]) -> Result<Prompt> {
        let images = images
            .iter()
            .map(|image| {
                Ok(Image {
                    number: image.number,
                    bytes: read_file(&image.path(&self.dir))?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Prompt {
            text: text.to_owned(),
            images,
        })
    }

    fn rebuild_context(&self, history: &[Entry]) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for (index, entry) in history.iter().enumerate() {
            match entry {
                Entry::User {
                    text,
                    images,
                    prompt_id,
                    ..
                } => items.push(
                    self.restore_prompt(text, images)?
                        .message(text, *prompt_id)?,
                ),
                Entry::Assistant { text, .. } if !is_commentary(history, index) => {
                    items.push(json!({"role": "assistant", "content": text}))
                }
                _ => {}
            }
        }
        Ok(items)
    }

    fn recover_rewind(&mut self) -> Result<()> {
        // Older releases could leave a pending rewind behind.
        let path = self.dir.join("rewind.pending.json");
        if path.try_exists()? {
            let PendingRewind { keep, items } = read_json(&path)?;
            self.finish_rewind(
                keep,
                items,
                &mut ModelContext::empty(&self.dir),
                &mut self.usage()?,
            )?;
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn finish_rewind(
        &mut self,
        keep: usize,
        items: Vec<Value>,
        context: &mut ModelContext,
        usage: &mut SessionUsage,
    ) -> Result<()> {
        let transcript = stage_json(&context.path(), &Transcript { items: &items })?;
        context.persist_editable(transcript)?;
        context.items = items;
        context.remove_backup()?;
        context.fallback = None;
        self.metric(&json!({"type": "rewind"}))?;
        usage.clear_last();
        self.record(&Entry::Rewind { keep })
    }

    pub fn fork(&self, root: &Path, context: &ModelContext) -> Result<(Self, ModelContext)> {
        let info = SessionInfo {
            id: Uuid::new_v4(),
            forked_from: Some(self.info.id),
            fork_offset: self.journal_bytes,
            ..self.info.clone()
        };
        let dir = root.join("sessions").join(info.id.to_string());
        fs::create_dir(&dir)?;
        let mut session = Self::lock(dir, info)?;
        if self.journal_bytes > 0 {
            let source = File::open(self.dir.join("journal.jsonl"))?;
            let mut dest = File::create(session.dir.join("journal.jsonl"))?;
            session.journal_bytes = std::io::copy(&mut source.take(self.journal_bytes), &mut dest)?;
            ensure!(
                session.journal_bytes == self.journal_bytes,
                "Incomplete session journal"
            );
        }

        let images = self.dir.join("images");
        if images.exists() {
            let destination = session.dir.join("images");
            fs::create_dir(&destination)?;
            for entry in fs::read_dir(images)? {
                let entry = entry?;
                fs::copy(entry.path(), destination.join(entry.file_name()))?;
            }
        }

        let mut context = ModelContext {
            dir: session.dir.clone(),
            items: context.items.clone(),
            fallback: context.fallback.clone(),
            stamp: None,
        };
        context.save()?;
        write_json(&session.dir.join("session.json"), &session.info)?;
        Ok((session, context))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Metric {
    ModelCall {
        model: String,
        usage: Option<Usage>,
        tier: Option<String>,
    },
    Rewind,
    #[serde(other)]
    Other,
}

#[derive(Clone, Default)]
pub struct SessionUsage {
    pub model: String,
    pub last: Usage,
    pub tier: Option<String>,
    pub total_input: u64,
    pub total_output: u64,
    pub total_cached: u64,
    // Some responses have no cache breakdown.
    pub cache_reported_input: u64,
    pub total_reasoning: u64,
}

impl SessionUsage {
    fn clear_last(&mut self) {
        self.last = Usage::default();
        self.tier = None;
    }

    pub fn add(&mut self, model: &str, usage: Usage, tier: Option<String>) {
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
        self.total_reasoning += usage
            .output_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0);
        self.last = usage;
        self.tier = tier;
    }
}

#[derive(Deserialize, Serialize)]
struct Transcript<T> {
    items: T,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    identity: (u64, u64),
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn of(metadata: fs::Metadata) -> Self {
        Self {
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

pub enum ContextEdit {
    Loaded { before: usize, after: usize },
    Ignored(String),
}

pub struct ModelContext {
    dir: PathBuf,
    items: Vec<Value>,
    stamp: Option<FileStamp>,
    // While an edit is pending, append new messages to both versions so recovery keeps them.
    fallback: Option<Vec<Value>>,
}

impl ModelContext {
    fn empty(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            items: Vec::new(),
            stamp: None,
            fallback: None,
        }
    }

    fn open(dir: &Path) -> Result<Self> {
        let mut context = Self::empty(dir);
        if context.good_path().try_exists()? {
            // This may also be a permanent mirror left by an older release.
            context.items = read_json::<Transcript<Vec<Value>>>(&context.good_path())?.items;
        } else {
            let (items, stamp) = context
                .read_editable()?
                .context("Missing initial transcript")?;
            context.items = items;
            context.stamp = Some(stamp);
        }
        Ok(context)
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    fn good_path(&self) -> PathBuf {
        self.dir.join("transcript.last-good.json")
    }

    pub fn items(&self) -> &[Value] {
        &self.items
    }

    fn read_editable(&self) -> Result<Option<(Vec<Value>, FileStamp)>> {
        let path = self.path();
        let stamp = FileStamp::of(
            path.metadata()
                .with_context(|| format!("Could not read {}", path.display()))?,
        );
        if self.stamp.as_ref() == Some(&stamp) {
            return Ok(None);
        }

        let file = File::open(&path)?;
        let stamp = FileStamp::of(file.metadata()?);
        let transcript: Transcript<Vec<Value>> = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Invalid JSON in {}", path.display()))?;
        validate(&transcript.items)?;
        Ok(Some((transcript.items, stamp)))
    }

    pub fn reload(&mut self) -> Result<Option<ContextEdit>> {
        match self.read_editable() {
            Ok(Some((items, stamp))) => {
                if items == self.items {
                    if self.fallback.is_none() {
                        self.remove_backup()?;
                    }
                    self.stamp = Some(stamp);
                    return Ok(None);
                }

                if self.fallback.is_none() {
                    write_json(&self.good_path(), &Transcript { items: &self.items })?;
                }
                let old = std::mem::replace(&mut self.items, items);
                let old_count = old.len();
                self.fallback.get_or_insert(old);
                self.stamp = Some(stamp);
                Ok(Some(ContextEdit::Loaded {
                    before: old_count,
                    after: self.items.len(),
                }))
            }
            Ok(None) => Ok(None),
            Err(err) => {
                let staged = stage_json(&self.path(), &Transcript { items: &self.items })?;
                self.persist_editable(staged)?;
                if self.fallback.is_none() {
                    self.remove_backup()?;
                }
                Ok(Some(ContextEdit::Ignored(format!("{err:#}"))))
            }
        }
    }

    pub fn append(&mut self, items: Vec<Value>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.extend(items.iter().cloned());
        }
        self.items.extend(items);
        self.save()
    }

    pub fn accept_edit(&mut self) -> Result<()> {
        if self.fallback.is_some() {
            self.remove_backup()?;
            self.fallback = None;
        }
        Ok(())
    }

    fn remove_backup(&self) -> Result<()> {
        match fs::remove_file(self.good_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn fallback_items(&self) -> Option<&[Value]> {
        self.fallback.as_deref()
    }

    pub fn revert_edit(&mut self) -> Result<bool> {
        let items = self
            .fallback
            .as_ref()
            .context("No previous transcript to restore")?;
        let path = self.path();
        let staged = stage_json(&path, &Transcript { items })?;
        let current = fs::metadata(&path).ok().map(FileStamp::of);
        let unchanged = current.is_some() && current == self.stamp;
        if unchanged {
            self.persist_editable(staged)?;
            self.remove_backup()?;
        } else {
            // The response used the fallback, not the newer edit on disk.
            self.stamp = None;
        }
        self.items = self.fallback.take().unwrap();
        Ok(unchanged)
    }

    fn save(&mut self) -> Result<()> {
        self.stamp = None;
        let editable = stage_json(&self.path(), &Transcript { items: &self.items })?;
        if let Some(fallback) = &self.fallback {
            write_json(&self.good_path(), &Transcript { items: fallback })?;
        }
        self.persist_editable(editable)
    }

    fn persist_editable(&mut self, staged: tempfile::NamedTempFile) -> Result<()> {
        let before = FileStamp::of(staged.as_file().metadata()?);
        let file = staged.persist(self.path())?;
        let after = FileStamp::of(file.metadata()?);
        // Rename can change ctime. Don't cache an in-place edit racing publication.
        self.stamp =
            (before.modified == after.modified && before.len == after.len).then_some(after);
        Ok(())
    }
}

pub fn python_store(history: &[Entry]) -> Option<String> {
    history.iter().rev().find_map(|entry| match entry {
        Entry::Activity { python_store, .. } => python_store.clone(),
        _ => None,
    })
}

pub fn is_commentary(history: &[Entry], index: usize) -> bool {
    match history.get(index) {
        Some(Entry::Assistant {
            commentary: true, ..
        }) => true,
        Some(Entry::Assistant {
            commentary: false, ..
        }) => history[index + 1..]
            .iter()
            .take_while(|entry| !matches!(entry, Entry::User { .. }))
            .any(|entry| matches!(entry, Entry::Activity { .. })),
        _ => false,
    }
}

fn transcript_prefix<'a>(history: &[Entry], items: &'a [Value]) -> Option<&'a [Value]> {
    let mut transcript_users = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item["role"] == "user");
    let mut cut = 0;

    for entry in history {
        let Entry::User { text, .. } = entry else {
            continue;
        };
        let (index, item) = transcript_users.next()?;
        let content = &item["content"];
        let current = content.as_str().or_else(|| {
            content
                .as_array()?
                .iter()
                .find(|part| part["type"] == "input_text")?["text"]
                .as_str()
        });
        if current != Some(text.as_str()) {
            return None;
        }
        cut = index;
    }

    let prefix = &items[..cut];
    validate(prefix).ok()?;
    Some(prefix)
}

fn validate(items: &[Value]) -> Result<()> {
    let mut pending = HashSet::new();

    for item in items {
        let kind = item.get("type").and_then(Value::as_str);
        if kind == Some("function_call") || kind == Some("function_call_output") {
            let id = item["call_id"]
                .as_str()
                .context("Tool item has no call ID")?;
            if kind == Some("function_call") {
                ensure!(pending.insert(id), "Duplicate tool call {id}");
            } else {
                ensure!(pending.remove(id), "Tool result has no matching call: {id}");
            }
            continue;
        }
        if matches!(item["role"].as_str(), Some("user" | "developer" | "system")) {
            ensure!(
                pending.is_empty(),
                "A new message separates a tool call from its result"
            );
        }
        ensure!(
            kind.is_some() || item["role"].is_string(),
            "Expected a transcript item with a type or role"
        );
    }

    ensure!(pending.is_empty(), "A tool call has no result");
    Ok(())
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("Could not read {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("Invalid JSON in {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    stage_json(path, value)?.persist(path)?;
    Ok(())
}

fn stage_json(path: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().context("File has no parent directory")?;
    // NamedTempFile creates the replacement with mode 0600 on Unix.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    serde_json::to_writer_pretty(&mut writer, value)?;
    writeln!(writer)?;
    writer.flush()?;
    drop(writer);
    Ok(file)
}
