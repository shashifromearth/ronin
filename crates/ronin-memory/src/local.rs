//! File-backed storage for running Ronin on one machine without MongoDB or Qdrant.
//!
//! * [`FileStore`]: the whole `NoSqlStore` (tasks, runs, steps, checkpoints, artifacts, drafts,
//!   the audit chain) in one JSON snapshot.
//! * [`FileIndex`]: memory records with their embeddings in one JSON file, served from an
//!   in-process vector store and BM25 index rebuilt on load. Pass it to
//!   [`HybridMemory::new`](crate::HybridMemory::new) as both `vectors` and `lexical`.
//!
//! Both are safe for several Ronin processes on the same machine (`ronin serve` plus a CLI
//! approving a draft): every write takes a lock file, reloads the file if another process changed
//! it, applies the change, and replaces the file atomically (write to a temp file, then rename).
//! Reads reload when the file changed. A crash leaves either the old or the new file, never half
//! of one. For a team or real volume, use MongoDB and Qdrant.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use ronin_core::artifact::Artifact;
use ronin_core::audit::{AuditEntry, GENESIS_HASH, SealedAuditEntry};
use ronin_core::draft::Draft;
use ronin_core::ids::{DraftId, MemoryId, RunId, TaskId};
use ronin_core::memory::{MemoryRecord, MetadataFilter};
use ronin_core::repo::RepoRef;
use ronin_core::run::{Checkpoint, IdempotencyKey, Run, RunState, Step};
use ronin_core::task::{Task, TrackerKind};
use ronin_core::traits::memory::{ScoredRecord, VectorStore};
use ronin_core::traits::store::{
    ArtifactFilter, ArtifactStore, AuditLog, DraftFilter, DraftStore, RunFilter, RunStore, TaskFilter, TaskStore,
};
use ronin_core::{Result, RoninError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::lexical::{InMemoryLexical, LexicalIndex};
use crate::vector::InMemoryVectorStore;

const FORMAT_VERSION: u32 = 1;
const LOCK_TIMEOUT: Duration = Duration::from_secs(15);
/// A lock file older than this belongs to a process that died holding it.
const STALE_LOCK: Duration = Duration::from_secs(60);

// ---- files ---------------------------------------------------------------------------------

/// Identifies one version of a file on disk: changed size or mtime means another process wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    Some(Stamp {
        modified: meta.modified().ok()?,
        len: meta.len(),
    })
}

fn io_error(path: &Path, what: &str, e: impl std::fmt::Display) -> RoninError {
    RoninError::Other(format!("{what} `{}`: {e}", path.display()))
}

/// Held while a process rewrites a file; removed on drop.
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    fn acquire(target: &Path) -> Result<Self> {
        let path = target.with_extension("lock");
        // A fresh install: the data directory does not exist until the first write.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).map_err(|e| io_error(dir, "cannot create", e))?;
        }
        let started = Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self { path });
                }
                // Windows reports a lock file that is being deleted as "access denied".
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    let stale = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .is_some_and(|age| age > STALE_LOCK);
                    if stale {
                        tracing::warn!(lock = %path.display(), "removing a stale lock file");
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if started.elapsed() > LOCK_TIMEOUT {
                        return Err(io_error(
                            &path,
                            "timed out waiting for lock",
                            "another Ronin process holds it",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => return Err(io_error(&path, "cannot create lock", e)),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn read_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) if bytes.is_empty() => Ok(T::default()),
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io_error(path, "corrupt state file", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(io_error(path, "cannot read", e)),
    }
}

/// Write-then-rename, so readers and crashes only ever see a whole file.
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| io_error(dir, "cannot create", e))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec(value)?;
    {
        let mut file = File::create(&tmp).map_err(|e| io_error(&tmp, "cannot write", e))?;
        file.write_all(&bytes).map_err(|e| io_error(&tmp, "cannot write", e))?;
        file.sync_all().map_err(|e| io_error(&tmp, "cannot sync", e))?;
    }
    // Windows refuses to replace a file another process has open for a moment; retry briefly.
    let mut attempts = 0;
    loop {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(io_error(path, "cannot replace", e));
            }
        }
    }
}

// ---- FileStore -------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Snapshot {
    version: u32,
    tasks: Vec<Task>,
    runs: Vec<Run>,
    steps: Vec<Step>,
    checkpoints: Vec<Checkpoint>,
    artifacts: Vec<Artifact>,
    drafts: Vec<Draft>,
    audit: Vec<SealedAuditEntry>,
}

struct Cache {
    snapshot: Snapshot,
    stamp: Option<Stamp>,
}

pub struct FileStore {
    path: PathBuf,
    cache: Mutex<Cache>,
}

impl FileStore {
    /// Opens (or starts) the store at `path`, e.g. `.ronin/state.json`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let snapshot: Snapshot = read_json(&path)?;
        if snapshot.version > FORMAT_VERSION {
            return Err(RoninError::Config(format!(
                "`{}` was written by a newer Ronin (format {}); upgrade to read it",
                path.display(),
                snapshot.version
            )));
        }
        let stamp = stamp(&path);
        Ok(Self {
            path,
            cache: Mutex::new(Cache { snapshot, stamp }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn refresh(&self, cache: &mut Cache) -> Result<()> {
        let now = stamp(&self.path);
        if now != cache.stamp {
            cache.snapshot = read_json(&self.path)?;
            cache.stamp = now;
        }
        Ok(())
    }

    fn read<T>(&self, f: impl FnOnce(&Snapshot) -> T) -> Result<T> {
        let mut cache = self.lock();
        self.refresh(&mut cache)?;
        Ok(f(&cache.snapshot))
    }

    /// Lock, reload, change, persist. A failed change persists nothing.
    fn write<T>(&self, f: impl FnOnce(&mut Snapshot) -> Result<T>) -> Result<T> {
        // In-process writers queue on the mutex; the file lock only ever waits for other processes.
        let mut cache = self.lock();
        let _file_lock = FileLock::acquire(&self.path)?;
        self.refresh(&mut cache)?;
        let out = f(&mut cache.snapshot)?;
        cache.snapshot.version = FORMAT_VERSION;
        write_json(&self.path, &cache.snapshot)?;
        cache.stamp = stamp(&self.path);
        Ok(out)
    }
}

fn take<T>(items: impl Iterator<Item = T>, limit: Option<usize>) -> Vec<T> {
    items.take(limit.unwrap_or(usize::MAX)).collect()
}

#[async_trait]
impl TaskStore for FileStore {
    async fn upsert_task(&self, task: &Task) -> Result<TaskId> {
        self.write(|s| {
            let existing = s
                .tasks
                .iter_mut()
                .find(|t| t.external.tracker == task.external.tracker && t.external.key == task.external.key);
            Ok(match existing {
                Some(t) => {
                    let id = t.id;
                    *t = Task { id, ..task.clone() };
                    id
                }
                None => {
                    s.tasks.push(task.clone());
                    task.id
                }
            })
        })
    }

    async fn get_task(&self, id: TaskId) -> Result<Task> {
        self.read(|s| s.tasks.iter().find(|t| t.id == id).cloned())?
            .ok_or_else(|| RoninError::not_found("task", id))
    }

    async fn find_task(&self, tracker: TrackerKind, key: &str) -> Result<Option<Task>> {
        self.read(|s| {
            s.tasks
                .iter()
                .find(|t| t.external.tracker == tracker && t.external.key == key)
                .cloned()
        })
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> Result<Vec<Task>> {
        self.read(|s| {
            let mut tasks: Vec<Task> = s
                .tasks
                .iter()
                .filter(|t| filter.tracker.is_none_or(|k| t.external.tracker == k))
                .filter(|t| filter.statuses.is_empty() || filter.statuses.contains(&t.status))
                .filter(|t| {
                    filter
                        .repo
                        .as_ref()
                        .is_none_or(|r| t.repo.as_ref().map(RepoRef::key).as_ref() == Some(r))
                })
                .cloned()
                .collect();
            tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
            take(tasks.into_iter(), filter.limit)
        })
    }
}

#[async_trait]
impl RunStore for FileStore {
    async fn insert_run(&self, run: &Run) -> Result<()> {
        self.write(|s| {
            if s.runs.iter().any(|r| r.id == run.id) {
                return Err(RoninError::invalid_input(format!("run {} already exists", run.id)));
            }
            s.runs.push(run.clone());
            Ok(())
        })
    }

    async fn update_run(&self, run: &Run) -> Result<()> {
        self.write(|s| {
            let slot = s
                .runs
                .iter_mut()
                .find(|r| r.id == run.id)
                .ok_or_else(|| RoninError::not_found("run", run.id))?;
            // Cancellation is final: a process still holding the run cannot write over it.
            if slot.state == RunState::Cancelled && run.state != RunState::Cancelled {
                return Err(RoninError::Cancelled);
            }
            *slot = run.clone();
            Ok(())
        })
    }

    async fn get_run(&self, id: RunId) -> Result<Run> {
        self.read(|s| s.runs.iter().find(|r| r.id == id).cloned())?
            .ok_or_else(|| RoninError::not_found("run", id))
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<Run>> {
        self.read(|s| {
            let runs = s
                .runs
                .iter()
                .filter(|r| filter.task_id.is_none_or(|id| r.task_id == id))
                .filter(|r| filter.states.is_empty() || filter.states.contains(&r.state))
                .filter(|r| filter.lane.as_ref().is_none_or(|l| &r.lane == l))
                .cloned();
            take(runs, filter.limit)
        })
    }

    async fn compare_and_set_state(
        &self,
        id: RunId,
        from: RunState,
        to: RunState,
        reason: Option<String>,
    ) -> Result<bool> {
        self.write(|s| {
            let run = s
                .runs
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| RoninError::not_found("run", id))?;
            if run.state != from {
                return Ok(false);
            }
            run.transition(to, reason)?;
            Ok(true)
        })
    }

    async fn save_step(&self, step: &Step) -> Result<()> {
        self.write(|s| {
            match s
                .steps
                .iter_mut()
                .find(|x| x.run_id == step.run_id && x.key == step.key)
            {
                Some(slot) => *slot = step.clone(),
                None => s.steps.push(step.clone()),
            }
            Ok(())
        })
    }

    async fn get_step(&self, run_id: RunId, key: &IdempotencyKey) -> Result<Option<Step>> {
        self.read(|s| s.steps.iter().find(|x| x.run_id == run_id && &x.key == key).cloned())
    }

    async fn list_steps(&self, run_id: RunId) -> Result<Vec<Step>> {
        self.read(|s| {
            let mut steps: Vec<Step> = s.steps.iter().filter(|x| x.run_id == run_id).cloned().collect();
            steps.sort_by_key(|x| x.index);
            steps
        })
    }

    async fn save_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        self.write(|s| {
            s.checkpoints.retain(|c| c.run_id != checkpoint.run_id);
            s.checkpoints.push(checkpoint.clone());
            Ok(())
        })
    }

    async fn load_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>> {
        self.read(|s| s.checkpoints.iter().find(|c| c.run_id == run_id).cloned())
    }
}

#[async_trait]
impl ArtifactStore for FileStore {
    async fn put_artifact(&self, artifact: &Artifact) -> Result<()> {
        self.write(|s| {
            s.artifacts.push(artifact.clone());
            Ok(())
        })
    }

    async fn list_artifacts(&self, filter: &ArtifactFilter) -> Result<Vec<Artifact>> {
        self.read(|s| {
            s.artifacts
                .iter()
                .filter(|a| filter.run_id.is_none_or(|id| a.run_id == id))
                .filter(|a| filter.task_id.is_none_or(|id| a.task_id == id))
                .filter(|a| filter.kinds.is_empty() || filter.kinds.contains(&a.kind))
                .cloned()
                .collect()
        })
    }
}

#[async_trait]
impl DraftStore for FileStore {
    async fn put_draft(&self, draft: &Draft) -> Result<()> {
        self.write(|s| {
            match s.drafts.iter_mut().find(|d| d.id == draft.id) {
                Some(slot) => *slot = draft.clone(),
                None => s.drafts.push(draft.clone()),
            }
            Ok(())
        })
    }

    async fn get_draft(&self, id: DraftId) -> Result<Draft> {
        self.read(|s| s.drafts.iter().find(|d| d.id == id).cloned())?
            .ok_or_else(|| RoninError::not_found("draft", id))
    }

    async fn list_drafts(&self, filter: &DraftFilter) -> Result<Vec<Draft>> {
        self.read(|s| {
            let drafts = s
                .drafts
                .iter()
                .rev()
                .filter(|d| filter.statuses.is_empty() || filter.statuses.contains(&d.status))
                .filter(|d| filter.run_id.is_none_or(|id| d.run_id == Some(id)))
                .filter(|d| filter.task_id.is_none_or(|id| d.task_id == Some(id)))
                .cloned();
            take(drafts, filter.limit)
        })
    }
}

#[async_trait]
impl AuditLog for FileStore {
    async fn append(&self, entry: AuditEntry) -> Result<SealedAuditEntry> {
        self.write(|s| {
            let seq = s.audit.len() as u64 + 1;
            let prev = s.audit.last().map_or(GENESIS_HASH, |e| e.hash.as_str()).to_string();
            let sealed = entry.seal(seq, &prev)?;
            s.audit.push(sealed.clone());
            Ok(sealed)
        })
    }

    async fn list_audit(&self, after_seq: u64, limit: usize) -> Result<Vec<SealedAuditEntry>> {
        self.read(|s| {
            s.audit
                .iter()
                .filter(|e| e.seq > after_seq)
                .take(limit)
                .cloned()
                .collect()
        })
    }

    async fn audit_head(&self) -> Result<Option<SealedAuditEntry>> {
        self.read(|s| s.audit.last().cloned())
    }
}

// ---- FileIndex -------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct IndexFile {
    version: u32,
    dimensions: Option<usize>,
    records: Vec<MemoryRecord>,
}

/// The in-process indexes, rebuilt whenever the file changes underneath them.
struct Loaded {
    vectors: InMemoryVectorStore,
    lexical: InMemoryLexical,
    records: HashMap<MemoryId, MemoryRecord>,
    dimensions: Option<usize>,
    stamp: Option<Stamp>,
}

impl Loaded {
    async fn build(file: IndexFile, stamp: Option<Stamp>) -> Result<Self> {
        let loaded = Self {
            vectors: InMemoryVectorStore::new(),
            lexical: InMemoryLexical::default(),
            records: file.records.iter().map(|r| (r.id, r.clone())).collect(),
            dimensions: file.dimensions,
            stamp,
        };
        if let Some(dimensions) = file.dimensions {
            loaded.vectors.ensure_collection(dimensions).await?;
            let embedded: Vec<MemoryRecord> = file.records.iter().filter(|r| r.embedding.is_some()).cloned().collect();
            if !embedded.is_empty() {
                loaded.vectors.upsert(&embedded).await?;
            }
        }
        if !file.records.is_empty() {
            loaded.lexical.index(&file.records).await?;
        }
        Ok(loaded)
    }

    fn file(&self) -> IndexFile {
        let mut records: Vec<MemoryRecord> = self.records.values().cloned().collect();
        records.sort_by_key(|r| r.metadata.created_at);
        IndexFile {
            version: FORMAT_VERSION,
            dimensions: self.dimensions,
            records,
        }
    }
}

pub struct FileIndex {
    path: PathBuf,
    state: RwLock<Loaded>,
    /// Serializes this process's writers before they take the file lock, so a task never spins
    /// on the lock while another task of the same runtime holds it across an await.
    writer: tokio::sync::Mutex<()>,
}

impl FileIndex {
    /// Opens (or starts) the index at `path`, e.g. `.ronin/memory.json`.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let file: IndexFile = read_json(&path)?;
        let stamp = stamp(&path);
        Ok(Self {
            state: RwLock::new(Loaded::build(file, stamp).await?),
            path,
            writer: tokio::sync::Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn len(&self) -> usize {
        self.state.read().await.records.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    async fn refresh(&self) -> Result<()> {
        let now = stamp(&self.path);
        if self.state.read().await.stamp != now {
            let mut state = self.state.write().await;
            if state.stamp != now {
                *state = Loaded::build(read_json(&self.path)?, now).await?;
            }
        }
        Ok(())
    }

    /// Lock the file, reload if needed, apply `change` to the loaded state, persist.
    async fn write<F>(&self, change: F) -> Result<()>
    where
        F: AsyncFnOnce(&mut Loaded) -> Result<()>,
    {
        let _writer = self.writer.lock().await;
        let _file_lock = FileLock::acquire(&self.path)?;
        self.refresh().await?;
        let mut state = self.state.write().await;
        change(&mut state).await?;
        write_json(&self.path, &state.file())?;
        state.stamp = stamp(&self.path);
        Ok(())
    }
}

#[async_trait]
impl VectorStore for FileIndex {
    async fn ensure_collection(&self, dimensions: usize) -> Result<()> {
        self.refresh().await?;
        match self.state.read().await.dimensions {
            Some(existing) if existing == dimensions => return Ok(()),
            Some(existing) => {
                return Err(RoninError::Config(format!(
                    "memory index `{}` holds {existing}-dimension vectors, but the embedder makes {dimensions}; \
                     use a new index file after changing embedding models",
                    self.path.display()
                )));
            }
            None => {}
        }
        self.write(async |state| {
            state.vectors.ensure_collection(dimensions).await?;
            state.dimensions = Some(dimensions);
            Ok(())
        })
        .await
    }

    async fn upsert(&self, records: &[MemoryRecord]) -> Result<()> {
        self.write(async |state| {
            state.vectors.upsert(records).await?;
            for record in records {
                state.records.insert(record.id, record.clone());
            }
            Ok(())
        })
        .await
    }

    async fn search(&self, vector: &[f32], filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        self.refresh().await?;
        self.state.read().await.vectors.search(vector, filter, k).await
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        self.write(async |state| {
            VectorStore::delete(&state.vectors, ids).await?;
            LexicalIndex::delete(&state.lexical, ids).await?;
            for id in ids {
                state.records.remove(id);
            }
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl LexicalIndex for FileIndex {
    async fn index(&self, records: &[MemoryRecord]) -> Result<()> {
        self.write(async |state| {
            state.lexical.index(records).await?;
            for record in records {
                // Keep the embedding the vector side stored, if this copy has none.
                let embedding = record
                    .embedding
                    .clone()
                    .or_else(|| state.records.get(&record.id).and_then(|r| r.embedding.clone()));
                state.records.insert(
                    record.id,
                    MemoryRecord {
                        embedding,
                        ..record.clone()
                    },
                );
            }
            Ok(())
        })
        .await
    }

    async fn search(&self, query: &str, filter: &MetadataFilter, k: usize) -> Result<Vec<ScoredRecord>> {
        self.refresh().await?;
        self.state.read().await.lexical.search(query, filter, k).await
    }

    async fn delete(&self, ids: &[MemoryId]) -> Result<()> {
        VectorStore::delete(self, ids).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("ronin-local-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("state.json")
    }

    #[test]
    fn locks_exclude_and_clean_up() {
        let path = temp("lock");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let held = FileLock::acquire(&path).unwrap();
        assert!(path.with_extension("lock").exists());
        drop(held);
        assert!(!path.with_extension("lock").exists());
    }

    #[tokio::test]
    async fn the_first_write_creates_the_data_directory() {
        use ronin_core::traits::store::TaskStore;
        let path = temp("fresh").join("nested").join("state.json");
        assert!(!path.parent().unwrap().exists());
        let store = FileStore::open(&path).unwrap();
        store
            .upsert_task(&ronin_core::mock::sample_task("PROJ-1", "Fresh"))
            .await
            .unwrap();
        assert!(path.exists());

        let index_path = temp("fresh-index").join("memory.json");
        let index = FileIndex::open(&index_path).await.unwrap();
        VectorStore::ensure_collection(&index, 8).await.unwrap();
        assert!(index_path.exists());
    }

    #[test]
    fn corrupt_files_are_reported_not_overwritten() {
        let path = temp("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{not json").unwrap();
        let err = FileStore::open(&path).err().unwrap();
        assert!(err.to_string().contains("corrupt state file"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
    }
}
