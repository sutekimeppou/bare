use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::chat::{
    Entry, Image, PROMPT_ID, Prompt, Rewound, SavedChat, SavedImage, SessionInfo, SessionUsage,
    TranscriptEdit, Usage,
};
use crate::runtime::attachments::message;
use crate::storage::{read_json, stage_json, write_json};

#[derive(Deserialize)]
#[serde(untagged)]
enum Record {
    Entry(Entry),
    Metric(Metric),
}

// Store-only snapshots retain the original store.json representation.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
enum PythonSnapshot {
    Store(String),
    WithPrelude { store: String, prelude: String },
}

pub struct Session {
    pub info: SessionInfo,
    dir: PathBuf,
    // Rewinds append records too, so the byte offset identifies this tab's immutable prefix.
    journal_bytes: u64,
    snapshots: BTreeMap<Uuid, PythonSnapshot>,
    checkpoints: HashSet<Uuid>,
    latest: Option<Uuid>,
    // Offset of an unterminated final record, or EOF if it parsed successfully.
    tail: Option<u64>,
    writer: Option<File>,
}

impl Session {
    pub fn create(root: &Path, cwd: PathBuf, model: String) -> Self {
        let info = SessionInfo {
            id: Uuid::new_v4(),
            forked_from: None,
            fork_offset: 0,
            cwd,
            model,
            effort_overrides: BTreeMap::new(),
        };
        Self::new(root.join("sessions").join(info.id.to_string()), info)
    }

    fn new(dir: PathBuf, info: SessionInfo) -> Self {
        Self {
            info,
            dir,
            writer: None,
            journal_bytes: 0,
            snapshots: BTreeMap::new(),
            checkpoints: HashSet::new(),
            latest: None,
            tail: None,
        }
    }

    pub fn open(root: &Path, id: Uuid, model: Option<String>) -> Result<Self> {
        let dir = root.join("sessions").join(id.to_string());
        let info = read_json(&dir.join("session.json"))
            .with_context(|| format!("Could not open session {id}"))?;
        let mut session = Self::new(dir, info);
        session.journal_bytes = session.journal_len()?;
        if let Some(model) = model {
            let mut info = session.info.clone();
            info.model = model;
            session.update_info(info)?;
        }
        Ok(session)
    }

    pub(crate) fn update_info(&mut self, info: SessionInfo) -> Result<()> {
        if self.dir.try_exists()? {
            ensure!(
                self.begin_write()?,
                "Chat has changed in another tab. Reopen it before changing settings."
            );
            let current: SessionInfo = read_json(&self.dir.join("session.json"))?;
            ensure!(
                current.model == self.info.model
                    && current.effort_overrides == self.info.effort_overrides,
                "Settings changed in another tab. Reopen the chat."
            );
            write_json(&self.dir.join("session.json"), &info)?;
        }
        self.info = info;
        Ok(())
    }

    fn lock(dir: PathBuf, info: SessionInfo) -> Result<Self> {
        let writer = Self::try_writer(&dir)?.context("New session is already in use")?;
        Ok(Self {
            writer: Some(writer),
            ..Self::new(dir, info)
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
    pub(crate) fn begin_write(&mut self) -> Result<bool> {
        if self.writer.is_some() {
            return Ok(true);
        }

        if !self.dir.try_exists()? {
            fs::create_dir_all(&self.dir)?;
            self.writer = Self::try_writer(&self.dir)?;
            ensure!(self.writer.is_some(), "New session already in use");
            ModelContext::empty(&self.dir).save()?;
            write_json(&self.dir.join("session.json"), &self.info)?;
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

    #[must_use]
    pub(crate) fn persisted(&self) -> bool {
        self.journal_bytes > 0
    }

    pub(crate) fn is_writing(&self) -> bool {
        self.writer.is_some()
    }

    pub(crate) fn release(&mut self) {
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
        let sessions = root.join("sessions");
        let dirs = sessions
            .try_exists()?
            .then(|| fs::read_dir(sessions))
            .transpose()?;
        Ok(dirs
            .into_iter()
            .flatten()
            .filter_map(|entry| Self::session_file(entry).transpose()))
    }

    fn session_file(
        entry: std::io::Result<fs::DirEntry>,
    ) -> Result<Option<(SystemTime, PathBuf, SessionInfo)>> {
        let entry = entry?;
        let kind = entry.file_type()?;
        if !kind.is_dir() && !kind.is_symlink() {
            return Ok(None);
        }
        let dir = entry.path();
        let path = dir.join("session.json");
        match path.metadata() {
            Ok(meta) if meta.is_file() => Ok(Some((meta.modified()?, dir, read_json(&path)?))),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) fn saved_chats(root: &Path) -> Result<(Vec<SavedChat>, usize)> {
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
        let path = dir.join("journal.jsonl");
        let mut chat = SavedChat {
            info,
            journal_bytes: 0,
            preview: None,
        };
        if !path.try_exists()? {
            return Ok((modified, chat));
        }
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        chat.journal_bytes = metadata.len();
        file.seek(SeekFrom::Start(chat.info.fork_offset))?;
        // A missing preview shouldn't require replaying a long journal.
        for line in BufReader::new(file.take(256 * 1024))
            .lines()
            .map_while(Result::ok)
        {
            if let Ok(Entry::User { text, .. }) = serde_json::from_str(&line)
                && let Some(first) = text.lines().map(str::trim).find(|l| !l.is_empty())
            {
                chat.preview = Some(first.chars().take(160).collect());
                break;
            }
        }
        Ok((modified.max(metadata.modified()?), chat))
    }

    fn replay(&mut self) -> Result<(Vec<Entry>, SessionUsage)> {
        let mut entries = Vec::new();
        let mut totals = SessionUsage::default();
        if self.journal_bytes == 0 {
            return Ok((entries, totals));
        }
        let mut reader =
            BufReader::new(File::open(self.dir.join("journal.jsonl"))?.take(self.journal_bytes));
        let mut line = Vec::new();
        let mut offset = 0;
        loop {
            line.clear();
            let len = reader.read_until(b'\n', &mut line)?;
            if len == 0 {
                break;
            }
            let record = match serde_json::from_slice(&line) {
                Ok(record) => {
                    if !line.ends_with(b"\n") {
                        self.tail = Some(self.journal_bytes);
                    }
                    record
                }
                Err(_) if !line.ends_with(b"\n") => {
                    self.tail = Some(offset);
                    break;
                }
                Err(e) => return Err(e).context("Invalid journal record"),
            };
            match record {
                Record::Entry(Entry::Rewind { keep }) => {
                    ensure!(keep <= entries.len(), "Invalid rewind");
                    entries.truncate(keep);
                    totals.clear_last();
                }
                Record::Entry(entry) => {
                    entries.push(entry);
                }
                Record::Metric(Metric::ModelCall {
                    model,
                    usage: Some(usage),
                }) if offset >= self.info.fork_offset => totals.add(&model, &usage),
                Record::Metric(_) => {}
            }
            offset += len as u64;
        }
        Ok((entries, totals))
    }

    // Only prompt boundaries and the current state can be reached by rewind.
    // Keep this tab's versions so a later fork survives another tab's rewind.
    fn select_snapshots(&mut self, entries: &[Entry]) {
        self.latest = None;
        self.checkpoints.clear();
        for entry in entries {
            self.track_snapshot(entry);
        }
        self.snapshots
            .retain(|id, _| Some(*id) == self.latest || self.checkpoints.contains(id));
    }

    pub fn store(&self) -> Option<&str> {
        self.latest.map(|id| match &self.snapshots[&id] {
            PythonSnapshot::Store(store) | PythonSnapshot::WithPrelude { store, .. } => {
                store.as_str()
            }
        })
    }

    pub fn prelude(&self) -> &str {
        match self.latest.map(|id| &self.snapshots[&id]) {
            Some(PythonSnapshot::WithPrelude { prelude, .. }) => prelude,
            _ => "",
        }
    }

    fn track_snapshot(&mut self, entry: &Entry) {
        match entry {
            Entry::User { .. } => self.checkpoints.extend(self.latest),
            Entry::Activity {
                snapshot: Some(id), ..
            } => self.latest = Some(*id),
            _ => {}
        }
    }

    pub fn history(&mut self) -> Result<(Vec<Entry>, SessionUsage)> {
        let (entries, usage) = self.replay()?;
        let path = self.dir.join("store.json");
        if path.try_exists()? {
            self.snapshots = read_json(&path)?;
        }
        self.select_snapshots(&entries);
        ensure!(
            self.checkpoints
                .iter()
                .chain(&self.latest)
                .all(|key| self.snapshots.contains_key(key)),
            "Missing Python snapshot"
        );
        Ok((entries, usage))
    }

    pub(crate) fn save_snapshot(
        &mut self,
        store: Option<String>,
        prelude: Option<String>,
    ) -> Result<Option<Uuid>> {
        if store.is_none() && prelude.is_none() {
            return Ok(None);
        }
        let store = store.unwrap_or_else(|| self.store().unwrap_or("{}").to_owned());
        let prelude = prelude.unwrap_or_else(|| self.prelude().to_owned());
        let value = if prelude.is_empty() {
            PythonSnapshot::Store(store)
        } else {
            PythonSnapshot::WithPrelude { store, prelude }
        };
        if let Some(id) = self.latest
            && self.snapshots[&id] == value
        {
            return Ok(Some(id));
        }
        let id = Uuid::new_v4();
        // Retain the previous state until its replacement is journaled.
        self.snapshots
            .retain(|key, _| Some(*key) == self.latest || self.checkpoints.contains(key));
        self.snapshots.insert(id, value);
        write_json(&self.dir.join("store.json"), &self.snapshots)?;
        Ok(Some(id))
    }

    pub(crate) fn images(&self, images: &[SavedImage]) -> Result<Vec<Image>> {
        images
            .iter()
            .map(|image| {
                Ok(Image {
                    number: image.number,
                    bytes: fs::read(image.path(&self.dir))?,
                })
            })
            .collect()
    }

    pub(crate) fn record(&mut self, entry: &Entry) -> Result<()> {
        self.append_line(entry)?;
        self.track_snapshot(entry);
        Ok(())
    }

    pub fn append_line(&mut self, entry: &impl Serialize) -> Result<()> {
        ensure!(
            self.writer.is_some(),
            "Cannot append without session ownership"
        );
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("journal.jsonl"))?;
        // A crashed writer may have left an unterminated last line. Only touch it
        // under the writer lock, immediately before the next append.
        if let Some(end) = self.tail {
            if end == self.journal_bytes {
                line.insert(0, b'\n');
            } else {
                file.set_len(end)?;
                self.journal_bytes = end;
                self.tail = None;
            }
        }
        let start = self.journal_bytes;
        if let Err(error) = file.write_all(&line) {
            file.set_len(start)
                .context("Could not undo a partial journal append")?;
            return Err(error.into());
        }
        self.tail = None;
        self.journal_bytes += line.len() as u64;
        Ok(())
    }

    pub(crate) fn save_image(&self, image: &Image) -> Result<SavedImage> {
        let saved = SavedImage {
            number: image.number,
            id: Uuid::new_v4(),
        };
        let path = saved.path(&self.dir);
        fs::create_dir_all(path.parent().context("Invalid image directory")?)?;
        fs::write(path, &image.bytes)?;
        Ok(saved)
    }

    pub(crate) fn context(&self) -> Result<ModelContext> {
        let mut context = ModelContext::empty(&self.dir);
        if self.dir.try_exists()? {
            context.stamp = Some(context.path.metadata()?.modified()?);
            context.items = ModelContext::read(&context.path)?;
        }
        Ok(context)
    }

    pub(crate) fn rewind(
        &mut self,
        prompt_id: Uuid,
        context: &mut ModelContext,
        usage: &mut SessionUsage,
    ) -> Result<Rewound> {
        let (mut entries, _) = self.replay()?;
        let keep = entries
            .iter()
            .rposition(|e| matches!(e, Entry::User {prompt_id: id, ..} if *id == prompt_id))
            .context("This prompt is no longer in the chat")?;
        let Entry::User { text, images, .. } = entries.swap_remove(keep) else {
            unreachable!()
        };
        entries.truncate(keep);
        let draft = Prompt {
            text,
            images: self.images(&images)?,
        };
        let id = prompt_id.to_string();
        let cut = context
            .items
            .iter()
            .position(|item| item["role"] == "user" && item[PROMPT_ID] == id)
            .filter(|&cut| validate(&context.items[..cut]).is_ok());
        let stage = |items: &[Value]| stage_json(&context.path, &Transcript { items });
        if let Some(cut) = cut {
            let transcript = stage(&context.items[..cut])?;
            context.persist_editable(transcript)?;
            context.items.truncate(cut);
        } else {
            let items = self.rebuild_context(&entries)?;
            context.persist_editable(stage(&items)?)?;
            context.items = items;
        }
        context.fallback = None;
        self.record(&Entry::Rewind { keep })?;
        self.select_snapshots(&entries);
        if self.dir.join("store.json").exists() {
            // The journal already committed the rewind. Compaction can retry on the next save.
            let _ = write_json(&self.dir.join("store.json"), &self.snapshots);
        }
        usage.clear_last();
        Ok(Rewound {
            prompt_id,
            draft,
            rebuilt_context: cut.is_none(),
        })
    }

    fn rebuild_context(&self, entries: &[Entry]) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for entry in entries {
            match entry {
                Entry::User {
                    text,
                    images,
                    prompt_id,
                    ..
                } => {
                    let prompt = Prompt {
                        text: text.clone(),
                        images: self.images(images)?,
                    };
                    items.push(message(&prompt, &prompt.text, *prompt_id)?);
                }
                Entry::Assistant {
                    text,
                    commentary: false,
                    ..
                } => {
                    items.push(json!({"role": "assistant", "content": text}));
                }
                _ => {}
            }
        }
        Ok(items)
    }

    pub(crate) fn fork(&self, root: &Path, context: &ModelContext) -> Result<(Self, ModelContext)> {
        let info = SessionInfo {
            id: Uuid::new_v4(),
            forked_from: Some(self.info.id),
            fork_offset: self.tail.unwrap_or(self.journal_bytes),
            ..self.info.clone()
        };
        let dir = root.join("sessions").join(info.id.to_string());
        fs::create_dir(&dir)?;
        let mut session = Self::lock(dir, info)?;
        session.tail = self.tail.filter(|&end| end == self.journal_bytes);
        if session.info.fork_offset > 0 {
            let source = File::open(self.dir.join("journal.jsonl"))?;
            let mut dest = File::create(session.dir.join("journal.jsonl"))?;
            session.journal_bytes =
                std::io::copy(&mut source.take(session.info.fork_offset), &mut dest)?;
            ensure!(
                session.journal_bytes == session.info.fork_offset,
                "Incomplete session journal"
            );
        }

        if !self.snapshots.is_empty() {
            session.snapshots.clone_from(&self.snapshots);
            session.checkpoints.clone_from(&self.checkpoints);
            session.latest = self.latest;
            write_json(&session.dir.join("store.json"), &session.snapshots)?;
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
            path: session.dir.join("transcript.json"),
            ..context.clone()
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
    },

    #[serde(other)]
    Other,
}

#[derive(Deserialize, Serialize)]
struct Transcript<T> {
    items: T,
}

pub struct WorkingCopy {
    dir: tempfile::TempDir,
    initial: SystemTime,
}

impl WorkingCopy {
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("transcript.json")
    }

    pub fn publish(self, context: &mut ModelContext) -> Result<Option<TranscriptEdit>> {
        let path = self.path();
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "Expected a regular transcript file");
        if meta.modified()? == self.initial {
            return Ok(None);
        }
        let items = ModelContext::read(&path)?;
        if items == context.items {
            return Ok(None);
        }
        let target = &context.path;
        ensure!(
            Some(target.metadata()?.modified()?) == context.stamp,
            "Transcript changed while Python was running"
        );
        let staged = stage_json(target, &Transcript { items: &items })?;
        context.persist_editable(staged)?;
        Ok(Some(context.adopt(items)))
    }
}

#[derive(Clone, Default)]
pub struct ModelContext {
    path: PathBuf,
    pub items: Vec<Value>,
    stamp: Option<SystemTime>,
    // While an edit is pending, append new messages to both versions so recovery keeps them.
    pub fallback: Option<Vec<Value>>,
}

impl ModelContext {
    fn empty(dir: &Path) -> Self {
        Self {
            path: dir.join("transcript.json"),
            ..Self::default()
        }
    }

    pub(crate) fn working_copy(&self) -> Result<WorkingCopy> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transcript.json");
        fs::copy(&self.path, &path)?;
        Ok(WorkingCopy {
            dir,
            initial: path.metadata()?.modified()?,
        })
    }

    fn read(path: &Path) -> Result<Vec<Value>> {
        let transcript: Transcript<Vec<Value>> = read_json(path)?;
        validate(&transcript.items)?;
        Ok(transcript.items)
    }

    fn adopt(&mut self, items: Vec<Value>) -> TranscriptEdit {
        let old = std::mem::replace(&mut self.items, items);
        let before = old.len();
        self.fallback.get_or_insert(old);
        TranscriptEdit::Loaded {
            before,
            after: self.items.len(),
        }
    }

    pub fn reload(&mut self) -> Result<Option<TranscriptEdit>> {
        let path = &self.path;
        let stamp = path.metadata().and_then(|m| m.modified()).ok();
        if stamp.is_some() && self.stamp == stamp {
            return Ok(None);
        }
        match Self::read(path) {
            Ok(items) => {
                self.stamp = stamp;
                Ok((items != self.items).then(|| self.adopt(items)))
            }
            Err(err) => {
                self.save()?;
                Ok(Some(TranscriptEdit::Ignored(format!("{err:#}"))))
            }
        }
    }

    pub(crate) fn append(&mut self, items: Vec<Value>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.extend(items.iter().cloned());
        }
        self.items.extend(items);
        self.save()
    }

    pub(crate) fn revert_edit(&mut self) -> Result<bool> {
        let items = self
            .fallback
            .as_ref()
            .context("No previous transcript to restore")?;
        let path = &self.path;
        let staged = stage_json(path, &Transcript { items })?;
        let current = fs::metadata(path).and_then(|m| m.modified()).ok();
        let unchanged = current.is_some() && current == self.stamp;
        if unchanged {
            self.persist_editable(staged)?;
        } else {
            // The response used the fallback, not the newer edit on disk.
            self.stamp = None;
        }
        self.items = self.fallback.take().context("Missing transcript")?;
        Ok(unchanged)
    }

    fn save(&mut self) -> Result<()> {
        self.stamp = None;
        let editable = stage_json(&self.path, &Transcript { items: &self.items })?;
        self.persist_editable(editable)
    }

    fn persist_editable(&mut self, staged: tempfile::NamedTempFile) -> Result<()> {
        self.stamp = Some(staged.persist(&self.path)?.metadata()?.modified()?);
        Ok(())
    }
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
