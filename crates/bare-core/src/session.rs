use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use bare_auth::{read_json, stage_json, write_json};
use bare_proto::{
    Entry, Image, PROMPT_ID, Prompt, Rewound, SavedChat, SavedImage, SessionInfo, SessionUsage,
    Usage,
};
use bare_runtime::attachments::{message, read_file};
#[derive(Deserialize)]
#[serde(untagged)]
enum Record {
    Entry(Entry),
    Metric(Metric),
}

// One slot per surviving entry, excluding metrics. Rewind can seek directly to
// messages without keeping a second copy of the chat or decoding tool output.
#[derive(Clone, Copy)]
enum JournalEntry {
    Prompt { id: Uuid, offset: u64 },
    Reply(u64),
    Snapshot(Uuid),
    Other,
}

impl JournalEntry {
    fn at(entry: &Entry, offset: u64) -> Self {
        match entry {
            Entry::User { prompt_id, .. } => Self::Prompt {
                id: *prompt_id,
                offset,
            },
            Entry::Assistant {
                commentary: false, ..
            } => Self::Reply(offset),
            Entry::Activity {
                snapshot: Some(id), ..
            } => Self::Snapshot(*id),
            _ => Self::Other,
        }
    }
}

pub struct Session {
    pub info: SessionInfo,
    dir: PathBuf,
    // Rewinds append records too, so the byte offset identifies this tab's immutable prefix.
    journal_bytes: u64,
    index: Vec<JournalEntry>,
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

        Ok(Self {
            info,
            dir,
            writer: None,
            journal_bytes: 0,
            index: Vec::new(),
        })
    }

    pub fn open(root: &Path, id: Uuid, model: Option<String>) -> Result<Self> {
        let dir = root.join("sessions").join(id.to_string());
        let info = read_json(&dir.join("session.json"))
            .with_context(|| format!("Could not open session {id}"))?;
        let mut session = Self {
            info,
            dir,
            writer: None,
            journal_bytes: 0,
            index: Vec::new(),
        };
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
            info,
            dir,
            writer: Some(writer),
            journal_bytes: 0,
            index: Vec::new(),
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

        self.repair_tail::<Record>("journal.jsonl")?;
        self.journal_bytes = self.journal_len()?;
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
        let dirs = match fs::read_dir(root.join("sessions")) {
            Ok(dirs) => Some(dirs),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };

        Ok(dirs.into_iter().flatten().filter_map(|entry| {
            entry
                .map_err(anyhow::Error::from)
                .and_then(|entry| Self::session_file(&entry))
                .transpose()
        }))
    }

    fn session_file(entry: &fs::DirEntry) -> Result<Option<(SystemTime, PathBuf, SessionInfo)>> {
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
        let (modified, journal_bytes, preview) = match File::open(dir.join("journal.jsonl")) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                file.seek(SeekFrom::Start(info.fork_offset))?;
                // A missing preview shouldn't require replaying a long journal.
                let preview = BufReader::new(file.take(256 * 1024))
                    .lines()
                    .map_while(std::result::Result::ok)
                    .find_map(|line| match serde_json::from_str(&line).ok()? {
                        Entry::User { text, .. } => text
                            .lines()
                            .find(|line| !line.trim().is_empty())
                            .map(|line| line.trim().chars().take(160).collect()),
                        _ => None,
                    });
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

    pub(crate) fn replay(&mut self) -> Result<(Vec<Entry>, SessionUsage)> {
        self.index.clear();
        let mut entries = Vec::new();
        let mut totals = SessionUsage::default();
        if self.journal_bytes == 0 {
            return Ok((entries, totals));
        }
        let mut reader =
            BufReader::new(File::open(self.dir.join("journal.jsonl"))?.take(self.journal_bytes));
        let mut line = String::new();
        let mut offset = 0;
        loop {
            line.clear();
            let len = reader.read_line(&mut line)?;
            if len == 0 {
                break;
            }
            let record = match serde_json::from_str(&line) {
                Ok(record) => record,
                Err(_) if !line.ends_with('\n') => break,
                Err(e) => return Err(e).context("Invalid journal record"),
            };
            match record {
                Record::Entry(Entry::Rewind { keep }) => {
                    ensure!(keep <= entries.len(), "Invalid rewind");
                    self.index.truncate(keep);
                    entries.truncate(keep);
                    totals.clear_last();
                }
                Record::Entry(entry) => {
                    self.index.push(JournalEntry::at(&entry, offset));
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
    // Only the immutable snapshot key is journaled. Forks and rewinds select the
    // last surviving key, even when another tab has advanced the original chat.
    fn snapshots(&self) -> Result<BTreeMap<Uuid, String>> {
        let path = self.dir.join("store.json");
        if path.try_exists()? {
            read_json(&path)
        } else {
            Ok(BTreeMap::new())
        }
    }

    pub(crate) fn store(&self, keep: usize) -> Result<Option<String>> {
        let id = self.index[..keep]
            .iter()
            .rev()
            .find_map(|entry| match entry {
                JournalEntry::Snapshot(id) => Some(id),
                _ => None,
            });
        id.map(|id| {
            self.snapshots()?
                .remove(id)
                .context("Missing Python snapshot")
        })
        .transpose()
    }

    pub(crate) fn save_store(&self, value: &str) -> Result<Uuid> {
        let mut snapshots = self.snapshots()?;
        let id = Uuid::new_v4();
        snapshots.insert(id, value.to_owned());
        write_json(&self.dir.join("store.json"), &snapshots)?;
        Ok(id)
    }

    pub(crate) fn images(&self, images: &[SavedImage]) -> Result<Vec<Image>> {
        images
            .iter()
            .map(|image| {
                Ok(Image {
                    number: image.number,
                    bytes: read_file(&image.path(&self.dir))?,
                })
            })
            .collect()
    }

    pub(crate) fn record(&mut self, entry: &Entry) -> Result<()> {
        let offset = self.journal_bytes;
        self.journal_bytes = self.append_line("journal.jsonl", entry)?;
        match entry {
            Entry::Rewind { keep } => self.index.truncate(*keep),
            _ => self.index.push(JournalEntry::at(entry, offset)),
        }
        Ok(())
    }

    pub(crate) fn metric(&mut self, event: &Value) -> Result<()> {
        self.journal_bytes = self.append_line("journal.jsonl", event)?;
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
        if self.dir.try_exists()? {
            ModelContext::open(&self.dir)
        } else {
            Ok(ModelContext::empty(&self.dir))
        }
    }

    pub(crate) fn rewind(
        &mut self,
        prompt_id: Uuid,
        context: &mut ModelContext,
        usage: &mut SessionUsage,
    ) -> Result<(Rewound, Option<String>)> {
        let (keep, offset) = self
            .index
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, entry)| match entry {
                JournalEntry::Prompt { id, offset } if *id == prompt_id => Some((i, *offset)),
                _ => None,
            })
            .context("This prompt is no longer in the chat")?;
        let mut journal = BufReader::new(File::open(self.dir.join("journal.jsonl"))?);
        let Entry::User { text, images, .. } = read_entry(&mut journal, offset)? else {
            anyhow::bail!("Invalid prompt in session journal");
        };
        let draft = Prompt {
            text,
            images: self.images(&images)?,
        };
        let store = self.store(keep)?;

        let id = prompt_id.to_string();
        let cut = context
            .items
            .iter()
            .position(|item| item["role"] == "user" && item[PROMPT_ID] == id)
            .filter(|&cut| validate(&context.items[..cut]).is_ok());
        let stage = |items: &[Value]| stage_json(&context.path(), &Transcript { items });
        if let Some(cut) = cut {
            let transcript = stage(&context.items[..cut])?;
            context.persist_editable(transcript)?;
            context.items.truncate(cut);
        } else {
            let items = self.rebuild_context(&mut journal, keep)?;
            context.persist_editable(stage(&items)?)?;
            context.items = items;
        }
        context.fallback = None;
        self.record(&Entry::Rewind { keep })?;
        usage.clear_last();
        Ok((
            Rewound {
                prompt_id,
                draft,
                rebuilt_context: cut.is_none(),
            },
            store,
        ))
    }

    fn rebuild_context(&self, journal: &mut BufReader<File>, keep: usize) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for entry in &self.index[..keep] {
            let (JournalEntry::Prompt { offset, .. } | JournalEntry::Reply(offset)) = entry else {
                continue;
            };
            match read_entry(journal, *offset)? {
                Entry::User {
                    text,
                    images,
                    prompt_id,
                    ..
                } => {
                    let prompt = Prompt {
                        text,
                        images: self.images(&images)?,
                    };
                    items.push(message(&prompt, &prompt.text, prompt_id)?);
                }
                Entry::Assistant { text, .. } => {
                    items.push(json!({"role": "assistant", "content": text}));
                }
                _ => anyhow::bail!("Invalid message in session journal"),
            }
        }
        Ok(items)
    }

    pub(crate) fn fork(&self, root: &Path, context: &ModelContext) -> Result<(Self, ModelContext)> {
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
            session.index.clone_from(&self.index);
            let source = File::open(self.dir.join("journal.jsonl"))?;
            let mut dest = File::create(session.dir.join("journal.jsonl"))?;
            session.journal_bytes = std::io::copy(&mut source.take(self.journal_bytes), &mut dest)?;
            ensure!(
                session.journal_bytes == self.journal_bytes,
                "Incomplete session journal"
            );
        }

        let store = self.dir.join("store.json");
        if store.try_exists()? {
            fs::copy(store, session.dir.join("store.json"))?;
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

fn read_entry(journal: &mut BufReader<File>, offset: u64) -> Result<Entry> {
    journal.seek(SeekFrom::Start(offset))?;
    let mut line = String::new();
    journal.read_line(&mut line)?;
    serde_json::from_str(&line).context("Invalid journal record")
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

#[derive(PartialEq, Eq)]
struct FileStamp {
    identity: (u64, u64),
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    fn of(metadata: &fs::Metadata) -> Self {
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

// Workers edit private copies. Never publish a copy over newer conversation items.
pub(crate) struct WorkingCopy {
    dir: tempfile::TempDir,
    base: FileStamp,
    initial: FileStamp,
}

impl WorkingCopy {
    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join("transcript.json")
    }

    pub(crate) fn publish(&self, context: &ModelContext) -> Result<()> {
        let path = self.path();
        let metadata = path.symlink_metadata()?;
        ensure!(metadata.is_file(), "Expected a regular transcript file");
        if FileStamp::of(&metadata) == self.initial {
            return Ok(());
        }
        let edited = ModelContext::open(self.dir.path())?;
        let target = context.path();
        let staged = stage_json(
            &target,
            &Transcript {
                items: edited.items(),
            },
        )?;
        ensure!(
            FileStamp::of(&target.metadata()?) == self.base,
            "Transcript changed while Python was running. Retry on a fresh copy."
        );
        staged.persist(target)?;
        Ok(())
    }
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
        let (items, stamp) = context
            .read_editable()?
            .context("Missing initial transcript")?;
        context.items = items;
        context.stamp = Some(stamp);
        Ok(context)
    }

    #[must_use]
    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    #[must_use]
    pub(crate) fn items(&self) -> &[Value] {
        &self.items
    }

    pub(crate) fn working_copy(&self) -> Result<WorkingCopy> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transcript.json");
        let source = self.path();
        let base = FileStamp::of(&source.metadata()?);
        fs::copy(source, &path)?;
        Ok(WorkingCopy {
            dir,
            base,
            initial: FileStamp::of(&path.metadata()?),
        })
    }

    fn read_editable(&self) -> Result<Option<(Vec<Value>, FileStamp)>> {
        let path = self.path();
        let stamp = FileStamp::of(
            &path
                .metadata()
                .with_context(|| format!("Could not read {}", path.display()))?,
        );
        if self.stamp.as_ref() == Some(&stamp) {
            return Ok(None);
        }

        let file = File::open(&path)?;
        let stamp = FileStamp::of(&file.metadata()?);
        let transcript: Transcript<Vec<Value>> = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Invalid JSON in {}", path.display()))?;
        validate(&transcript.items)?;
        Ok(Some((transcript.items, stamp)))
    }

    pub(crate) fn reload(&mut self) -> Result<Option<ContextEdit>> {
        match self.read_editable() {
            Ok(Some((items, stamp))) => {
                if items == self.items {
                    self.stamp = Some(stamp);
                    return Ok(None);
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
                Ok(Some(ContextEdit::Ignored(format!("{err:#}"))))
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

    pub(crate) fn accept_edit(&mut self) {
        self.fallback = None;
    }
    #[must_use]
    pub(crate) fn fallback_items(&self) -> Option<&[Value]> {
        self.fallback.as_deref()
    }

    pub(crate) fn revert_edit(&mut self) -> Result<bool> {
        let items = self
            .fallback
            .as_ref()
            .context("No previous transcript to restore")?;
        let path = self.path();
        let staged = stage_json(&path, &Transcript { items })?;
        let current = fs::metadata(&path).ok().as_ref().map(FileStamp::of);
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
        let editable = stage_json(&self.path(), &Transcript { items: &self.items })?;
        self.persist_editable(editable)
    }

    fn persist_editable(&mut self, staged: tempfile::NamedTempFile) -> Result<()> {
        let before = FileStamp::of(&staged.as_file().metadata()?);
        let file = staged.persist(self.path())?;
        let after = FileStamp::of(&file.metadata()?);
        // Rename can change ctime. Don't cache an in-place edit racing publication.
        self.stamp =
            (before.modified == after.modified && before.len == after.len).then_some(after);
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
