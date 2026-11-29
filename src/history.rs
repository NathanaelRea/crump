//! Persistent append-only Project History and Active Revision recovery.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[cfg(test)]
use crate::project::load_project_sources;
use crate::{
    diagnostic::Diagnostic,
    media::{
        AssetInventory, AssetReadError, MAX_MEDIA_ASSET_BYTES, MAX_MEDIA_ASSETS,
        MAX_PROJECT_MEDIA_BYTES, read_project_asset_bytes, read_regular_asset_bytes,
        valid_asset_path, valid_sha256,
    },
    project::{
        MAX_PROJECT_SOURCE_BYTES, MAX_SOURCE_BYTES, PROJECT_FILE, ProjectBundle, RevisionId,
        hash_project_identity, load_project, load_project_sources_with_assets,
    },
};

const HISTORY_SCHEMA: u32 = 1;
const METADATA_DIR: &str = ".crump";
const SCHEMA: &str = "
BEGIN;
CREATE TABLE trees (
    id INTEGER PRIMARY KEY,
    revision TEXT NOT NULL UNIQUE
);
CREATE TABLE tree_files (
    tree_id INTEGER NOT NULL REFERENCES trees(id),
    path BLOB NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('source', 'media')),
    sha256 TEXT NOT NULL,
    byte_len INTEGER NOT NULL CHECK(byte_len >= 0),
    PRIMARY KEY(tree_id, path)
);
CREATE TABLE entries (
    id INTEGER PRIMARY KEY CHECK(id BETWEEN 1 AND 999999999999),
    tree_id INTEGER NOT NULL REFERENCES trees(id),
    parent INTEGER REFERENCES entries(id) CHECK(parent < id),
    restored_from INTEGER REFERENCES entries(id) CHECK(restored_from < id),
    origin_kind TEXT NOT NULL CHECK(origin_kind IN ('human', 'agent', 'system')),
    origin_name TEXT NOT NULL,
    summary TEXT NOT NULL,
    explanation TEXT NOT NULL,
    created_at TEXT NOT NULL,
    git_head TEXT,
    git_branch TEXT
);
CREATE TABLE active (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    entry_id INTEGER NOT NULL REFERENCES entries(id)
);
CREATE TABLE store_binding (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    project_root BLOB NOT NULL
);
CREATE TABLE source_transaction (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    journal BLOB NOT NULL
);
PRAGMA user_version = 1;
COMMIT;
";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The actor responsible for a Project History Entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangeOrigin {
    /// Stable origin class.
    pub kind: OriginKind,
    /// Human or Agent identity shown in history.
    pub name: String,
}

impl ChangeOrigin {
    /// Creates a human workspace origin.
    #[must_use]
    pub fn human(name: impl Into<String>) -> Self {
        Self {
            kind: OriginKind::Human,
            name: name.into(),
        }
    }

    /// Creates an external Authoring Agent origin.
    #[must_use]
    pub fn agent(name: impl Into<String>) -> Self {
        Self {
            kind: OriginKind::Agent,
            name: name.into(),
        }
    }

    /// Creates an internal bootstrap or recovery origin.
    #[must_use]
    pub fn system(name: impl Into<String>) -> Self {
        Self {
            kind: OriginKind::System,
            name: name.into(),
        }
    }
}

/// Project History origin class.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    /// Structured or direct workspace action.
    Human,
    /// Explicit external Agent publication.
    Agent,
    /// Bootstrap or maintenance action performed by Crump.
    System,
}

/// Required provenance for one successful publication.
#[derive(Debug, Clone)]
pub struct Publication {
    /// Actor responsible for the intended save.
    pub origin: ChangeOrigin,
    /// Concise description shown in the history list.
    pub summary: String,
    /// Why the change was made; required for Agent Changes.
    pub explanation: String,
    /// Source entry selected by History Restore.
    pub restored_from: Option<String>,
}

impl Publication {
    /// Creates ordinary publication provenance.
    #[must_use]
    pub fn new(
        origin: ChangeOrigin,
        summary: impl Into<String>,
        explanation: impl Into<String>,
    ) -> Self {
        Self {
            origin,
            summary: summary.into(),
            explanation: explanation.into(),
            restored_from: None,
        }
    }
}

/// One exact, append-only Project transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Metadata schema version.
    pub schema_version: u32,
    /// Fixed-width sequence identity.
    pub id: String,
    /// Monotonic local sequence.
    pub sequence: u64,
    /// Candidate content promoted by this entry.
    pub revision: RevisionId,
    /// RFC 3339 UTC creation time.
    pub created_at: String,
    /// Actor provenance.
    pub origin: ChangeOrigin,
    /// Concise history-list text.
    pub summary: String,
    /// Human-readable rationale.
    pub explanation: String,
    /// Immediately preceding committed entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Earlier entry selected by History Restore.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<String>,
    /// Full Git commit at publication.
    pub git_head: Option<String>,
    /// Git branch at publication, if attached.
    pub git_branch: Option<String>,
    /// Incoming Git range and locally available commits, computed on read.
    pub git_transition: Option<GitTransition>,
    /// Exact source-file change summary.
    pub changes: Vec<SourceChange>,
}

/// Git context change between two entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitTransition {
    /// Parent entry's full commit SHA.
    pub from: String,
    /// Entry's full commit SHA.
    pub to: String,
    /// Most recent commits touching the Project, capped at 20.
    pub commits: Vec<GitCommit>,
    /// Whether the commit list reached its limit and more commits exist.
    pub truncated: bool,
}

/// One incoming Git commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitCommit {
    /// Abbreviated commit SHA.
    pub short_sha: String,
    /// Commit author name.
    pub author: String,
    /// Commit subject.
    pub subject: String,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take().expect("piped Git stdout");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(256 * 1024).read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() && reader.is_finished() => {
                let bytes = reader.join().ok()?.ok()?;
                return (bytes.len() < 256 * 1024).then(|| {
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\n')
                        .to_owned()
                });
            }
            Ok(Some(status)) if !status.success() => return None,
            Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn git_head(root: &Path) -> Option<String> {
    if git(root, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return None;
    }
    git(root, &["rev-parse", "HEAD"]).filter(|sha| valid_git_sha(sha))
}

fn valid_git_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn git_transition(root: &Path, from: Option<&str>, to: Option<&str>) -> Option<GitTransition> {
    let (from, to) = (from?, to?);
    if from == to || !valid_git_sha(from) || !valid_git_sha(to) {
        return None;
    }
    // A range between two fixed commits never changes, so successful lookups are
    // memoized: every workspace History reload would otherwise spawn one `git log`
    // per transition in the whole history.
    type TransitionCache = Mutex<HashMap<(PathBuf, String, String), GitTransition>>;
    static CACHE: OnceLock<TransitionCache> = OnceLock::new();
    let key = (root.to_owned(), from.to_owned(), to.to_owned());
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(hit) = cache.lock().ok().and_then(|cache| cache.get(&key).cloned()) {
        return Some(hit);
    }
    let range = format!("{from}..{to}");
    let log = git(
        root,
        &[
            "--no-pager",
            "log",
            "--no-show-signature",
            "-z",
            "-21",
            "--format=%h%x00%an%x00%s",
            &range,
            "--",
            ".",
        ],
    );
    let resolved = log.is_some();
    let mut commits: Vec<_> = log
        .map(|output| {
            let fields: Vec<_> = output.split_terminator('\0').collect();
            fields
                .as_chunks::<3>()
                .0
                .iter()
                .map(|fields| GitCommit {
                    short_sha: fields[0].to_owned(),
                    author: fields[1].to_owned(),
                    subject: fields[2].to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();
    let truncated = commits.len() > 20;
    commits.truncate(20);
    let transition = GitTransition {
        from: from.to_owned(),
        to: to.to_owned(),
        commits,
        truncated,
    };
    // Unresolved ranges (commits not fetched yet, timeout) are retried next time, and so are
    // shallow clones: `git log` stops silently at the shallow boundary, and a later deepen
    // can reveal more of the same range.
    let complete = resolved
        && git(root, &["rev-parse", "--is-shallow-repository"]).as_deref() == Some("false");
    if complete && let Ok(mut cache) = cache.lock() {
        cache.insert(key, transition.clone());
    }
    Some(transition)
}

/// One file-level transition in a History Entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceChange {
    /// Stable Project-relative path.
    pub path: PathBuf,
    /// Transition kind.
    pub kind: SourceChangeKind,
    /// Prior exact-byte hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    /// New exact-byte hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    /// Changed line count for quick inspection.
    pub changed_lines: usize,
}

/// File-level source transition kind.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceChangeKind {
    /// New authoritative source file.
    Added,
    /// Existing source bytes changed.
    Modified,
    /// Source ceased to belong to the Project.
    Removed,
}

/// Persistent pointer to the Active Revision. Source remains authoritative.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveState {
    /// Metadata schema.
    pub schema_version: u32,
    /// Committed entry producing runtime audio.
    pub active_entry: String,
    /// Exact source revision represented by that entry.
    pub active_revision: RevisionId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotAsset {
    sha256: String,
    byte_len: u64,
}

struct SourceSnapshot {
    schema_version: u32,
    revision: RevisionId,
    sources: BTreeMap<PathBuf, String>,
    assets: BTreeMap<PathBuf, SnapshotAsset>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotManifest {
    revision: RevisionId,
    sources: BTreeMap<PathBuf, SnapshotAsset>,
    assets: BTreeMap<PathBuf, SnapshotAsset>,
}

#[derive(Serialize, Deserialize)]
struct SourceTransaction {
    previous_active_entry: Option<String>,
    before: SnapshotManifest,
    after: SnapshotManifest,
    before_asset_files: BTreeMap<PathBuf, SnapshotAsset>,
}

#[derive(Debug, Clone, Copy)]
enum SourcePublicationMode {
    Candidate,
    Restore,
}

struct SourceTransactionContext<'a> {
    root: &'a Path,
    before_asset_files: &'a BTreeMap<PathBuf, SnapshotAsset>,
}

/// Locked access to one Project's persistent history.
pub struct HistoryStore {
    root: PathBuf,
    metadata: PathBuf,
    db: Connection,
    _lock: File,
}

impl HistoryStore {
    /// Opens a Project History, creating its private metadata directories.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, HistoryError> {
        let root = fs::canonicalize(root.as_ref()).map_err(|source| HistoryError::Io {
            path: root.as_ref().to_path_buf(),
            source,
        })?;
        let metadata = history_directory(&root);
        Self::open_at(root, metadata)
    }

    fn open_at(root: PathBuf, metadata: PathBuf) -> Result<Self, HistoryError> {
        let default = root.join(METADATA_DIR);
        if !metadata.is_absolute() {
            return Err(HistoryError::Corrupt(
                "CRUMP_HISTORY_DIR must be absolute".into(),
            ));
        }
        for directory in [&default, &metadata] {
            if directory.join("history/snapshots").is_dir() {
                return Err(HistoryError::Corrupt(format!(
                    "legacy history layout. Delete `{}` to initialize a new store",
                    directory.display()
                )));
            }
        }
        // Directory fsyncs are only needed when this open creates storage; ordinary
        // reopens (every workspace History reload) stay free of synchronous I/O.
        let created = !metadata.join("history.db").exists();
        create_owned_directory(&metadata)?;
        let lock_path = metadata.join("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&lock_path)
            .map_err(|source| HistoryError::Io {
                path: lock_path,
                source,
            })?;
        lock.lock_exclusive().map_err(|source| HistoryError::Io {
            path: metadata.join("lock"),
            source,
        })?;
        let ignore = metadata.join(".gitignore");
        ensure_storage_type(&ignore, |kind| kind.is_file())?;
        match fs::read(&ignore) {
            Ok(bytes) if bytes == b"*\n" => {}
            Ok(_) => {
                return Err(HistoryError::Corrupt(format!(
                    "history directory {} already has a different .gitignore",
                    metadata.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(&ignore, b"*\n")?;
            }
            Err(source) => {
                return Err(HistoryError::Io {
                    path: ignore,
                    source,
                });
            }
        }
        create_owned_directory(&metadata.join("objects"))?;
        let db_path = metadata.join("history.db");
        for path in [&db_path, &metadata.join("history.db-journal")] {
            ensure_storage_type(path, |kind| kind.is_file())?;
        }
        let db = Connection::open(db_path)?;
        db.execute_batch(
            // Rollback journal, not WAL: the store is held under an exclusive lock, so WAL's
            // concurrent readers buy nothing, and its `-wal` file appearing on every open and
            // vanishing on every close would look like a History change to the workspace watcher.
            "PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )?;
        let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => db.execute_batch(SCHEMA)?,
            HISTORY_SCHEMA => {}
            _ => {
                return Err(HistoryError::Corrupt(format!(
                    "unsupported database schema {version}"
                )));
            }
        }
        bind_store(&db, &root, &metadata, metadata == default)?;
        if created {
            sync_directory(&metadata)?;
            if let Some(parent) = metadata.parent() {
                sync_directory(parent)?;
            }
        }
        let store = Self {
            root,
            metadata,
            db,
            _lock: lock,
        };
        store.recover_source_transaction()?;
        Ok(store)
    }

    pub(crate) fn storage_directory(&self) -> &Path {
        &self.metadata
    }

    /// Returns the current Active Revision pointer.
    ///
    /// This reads committed metadata. Snapshot consumers verify exact object bytes.
    pub fn active_state(&self) -> Result<Option<ActiveState>, HistoryError> {
        let id: Option<i64> = self
            .db
            .query_row(
                "SELECT entry_id FROM active WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|id| {
            let entry = self.entry_metadata(&format!("{id:012}"))?;
            Ok(ActiveState {
                schema_version: HISTORY_SCHEMA,
                active_entry: entry.id,
                active_revision: entry.revision,
            })
        })
        .transpose()
    }

    /// Loads the exact Active Revision independently of current Candidate files.
    pub fn active_bundle(&self) -> Result<Option<ProjectBundle>, HistoryError> {
        let Some(state) = self.active_state()? else {
            return Ok(None);
        };
        let snapshot = self.snapshot_sources(&state.active_revision)?;
        let asset_bytes = self.snapshot_asset_bytes(&snapshot)?;
        let bundle =
            load_project_sources_with_assets(self.root.clone(), snapshot.sources, &asset_bytes);
        if bundle.revision != state.active_revision || bundle.diagnostics.has_errors() {
            return Err(HistoryError::Corrupt(format!(
                "Active Revision {} no longer validates from its snapshot",
                state.active_revision
            )));
        }
        Ok(Some(bundle))
    }

    /// Publishes one complete, valid Candidate Revision and appends history.
    pub fn publish(
        &self,
        bundle: &ProjectBundle,
        publication: Publication,
    ) -> Result<HistoryEntry, HistoryError> {
        self.validate_publication(bundle, &publication)?;
        if self
            .active_state()?
            .is_some_and(|state| state.active_revision == bundle.revision)
        {
            return Err(HistoryError::AlreadyActive(bundle.revision.clone()));
        }
        self.publish_inner(bundle, publication)
    }

    /// Lists every committed entry with its on-demand source changes.
    pub fn list(&self) -> Result<Vec<HistoryEntry>, HistoryError> {
        let mut statement = self.db.prepare("SELECT id FROM entries ORDER BY id")?;
        let mut previous = None;
        let mut previous_head = None;
        statement
            .query_map([], |row| row.get::<_, i64>(0))?
            .map(|id| {
                let mut entry = self.entry_metadata(&format!("{:012}", id?))?;
                let after = self.snapshot_sources(&entry.revision)?;
                if entry.parent
                    != previous
                        .as_ref()
                        .map(|(id, _): &(String, SourceSnapshot)| id.clone())
                {
                    return Err(HistoryError::Corrupt(format!(
                        "invalid parent for entry {}",
                        entry.id
                    )));
                }
                entry.changes =
                    summarize_changes(previous.as_ref().map(|(_, snapshot)| snapshot), &after);
                entry.git_transition = git_transition(
                    &self.root,
                    previous_head.as_deref(),
                    entry.git_head.as_deref(),
                );
                previous_head.clone_from(&entry.git_head);
                previous = Some((entry.id.clone(), after));
                Ok(entry)
            })
            .collect()
    }

    /// Reads one committed entry and verifies its referenced objects.
    pub fn entry(&self, id: &str) -> Result<HistoryEntry, HistoryError> {
        let mut entry = self.entry_metadata(id)?;
        let after = self.snapshot(&entry.revision)?;
        let parent = entry
            .parent
            .as_ref()
            .map(|id| self.entry_metadata(id))
            .transpose()?;
        let before = parent
            .as_ref()
            .map(|parent| self.snapshot_sources(&parent.revision))
            .transpose()?;
        entry.changes = summarize_changes(before.as_ref(), &after);
        entry.git_transition = git_transition(
            &self.root,
            parent
                .as_ref()
                .and_then(|parent| parent.git_head.as_deref()),
            entry.git_head.as_deref(),
        );
        Ok(entry)
    }

    fn entry_metadata(&self, id: &str) -> Result<HistoryEntry, HistoryError> {
        if !valid_entry_id(id) {
            return Err(HistoryError::UnknownEntry(id.to_owned()));
        }
        let entry = self
            .db
            .query_row(
                "SELECT e.id, t.revision, e.created_at, e.origin_kind, e.origin_name,
                    e.summary, e.explanation, e.parent, e.restored_from, e.git_head, e.git_branch
             FROM entries e JOIN trees t ON t.id = e.tree_id WHERE e.id = ?",
                [id.parse::<i64>().expect("canonical entry id")],
                |row| {
                    let kind: String = row.get(3)?;
                    let kind = match kind.as_str() {
                        "human" => OriginKind::Human,
                        "agent" => OriginKind::Agent,
                        "system" => OriginKind::System,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    Ok(HistoryEntry {
                        schema_version: HISTORY_SCHEMA,
                        id: id.to_owned(),
                        sequence: row.get::<_, i64>(0)? as u64,
                        revision: RevisionId(row.get(1)?),
                        created_at: row.get(2)?,
                        origin: ChangeOrigin {
                            kind,
                            name: row.get(4)?,
                        },
                        summary: row.get(5)?,
                        explanation: row.get(6)?,
                        parent: row.get::<_, Option<i64>>(7)?.map(|id| format!("{id:012}")),
                        restored_from: row.get::<_, Option<i64>>(8)?.map(|id| format!("{id:012}")),
                        git_head: row.get(9)?,
                        git_branch: row.get(10)?,
                        git_transition: None,
                        changes: Vec::new(),
                    })
                },
            )
            .optional()?
            .ok_or_else(|| HistoryError::UnknownEntry(id.to_owned()))?;
        validate_entry_identity(&entry, id)?;
        Ok(entry)
    }

    /// Drafts a Git commit message from the local publication log.
    pub fn commit_message(&self) -> Result<Option<String>, HistoryError> {
        let head = git_head(&self.root);
        let baseline: Option<i64> = self.db.query_row(
            "SELECT COALESCE(
                (SELECT MAX(id) FROM entries WHERE git_head = ?
                   AND id < (SELECT MAX(id) FROM entries)),
                (SELECT MAX(id) FROM entries WHERE git_head <> ?))",
            params![head, head],
            |row| row.get(0),
        )?;
        let mut query = self
            .db
            .prepare("SELECT id FROM entries WHERE id > ? ORDER BY id DESC LIMIT ?")?;
        let limit = if baseline.is_some() { i64::MAX } else { 20 };
        let mut entries = query
            .query_map(params![baseline.unwrap_or(0), limit], |row| {
                let id: i64 = row.get(0)?;
                Ok(format!("{id:012}"))
            })?
            .map(|id| self.entry_metadata(&id?))
            .collect::<Result<Vec<_>, _>>()?;
        entries.reverse();
        let Some(first) = entries.first() else {
            return Ok(None);
        };
        let summary = first
            .summary
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let suffix = if entries.len() > 1 {
            format!(" (+{} more)", entries.len() - 1)
        } else {
            String::new()
        };
        let mut message: String = summary.chars().take(72 - suffix.len()).collect();
        message.push_str(&suffix);
        message.push('\n');
        for entry in entries {
            let summary = entry
                .summary
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let bullet = match entry.origin.kind {
                OriginKind::Agent => {
                    let explanation = entry.explanation.lines().collect::<Vec<_>>().join("\n  ");
                    format!("- (agent {}) {summary}: {explanation}", entry.origin.name)
                }
                OriginKind::Human => format!("- (you) {summary}"),
                OriginKind::System => format!("- (system) {summary}"),
            };
            message.push('\n');
            message.push_str(&bullet);
        }
        Ok(Some(message))
    }

    /// Produces an exact unified source diff against an entry's parent.
    pub fn diff(&self, id: &str) -> Result<String, HistoryError> {
        let entry = self.entry_metadata(id)?;
        let after = self.snapshot_sources(&entry.revision)?;
        let before = match &entry.parent {
            Some(parent) => {
                let parent = self.entry_metadata(parent)?;
                Some(self.snapshot_sources(&parent.revision)?)
            }
            None => None,
        };
        Ok(diff_snapshots(before.as_ref(), &after))
    }

    /// The exact Project an entry published, rebuilt from its snapshot.
    pub fn bundle_at(&self, id: &str) -> Result<ProjectBundle, HistoryError> {
        let entry = self.entry_metadata(id)?;
        let snapshot = self.snapshot_sources(&entry.revision)?;
        let asset_bytes = self.snapshot_asset_bytes(&snapshot)?;
        Ok(load_project_sources_with_assets(
            self.root.clone(),
            snapshot.sources,
            &asset_bytes,
        ))
    }

    /// The Project an entry published, parsed from its snapshot without decoding media: enough to
    /// show every value it held, far cheaper than [`HistoryStore::bundle_at`].
    pub fn project_at(&self, id: &str) -> Result<Option<crate::model::Project>, HistoryError> {
        let entry = self.entry_metadata(id)?;
        let snapshot = self.snapshot_sources(&entry.revision)?;
        Ok(
            load_project_sources_with_assets(self.root.clone(), snapshot.sources, &BTreeMap::new())
                .project,
        )
    }

    /// Produces an exact unified source diff from one entry's state to another's.
    pub fn diff_between(&self, from_id: &str, to_id: &str) -> Result<String, HistoryError> {
        let from = self.entry_metadata(from_id)?;
        let to = self.entry_metadata(to_id)?;
        let before = self.snapshot_sources(&from.revision)?;
        let after = self.snapshot_sources(&to.revision)?;
        Ok(diff_snapshots(Some(&before), &after))
    }

    /// Restores an earlier exact state as a new append-only entry.
    pub fn restore(
        &self,
        target_id: &str,
        origin: ChangeOrigin,
        explanation: impl Into<String>,
    ) -> Result<HistoryEntry, HistoryError> {
        let target = self.entry_metadata(target_id)?;
        let snapshot = self.snapshot_sources(&target.revision)?;
        let asset_bytes = self.snapshot_asset_bytes(&snapshot)?;
        let previous = load_project(&self.root).map_err(HistoryError::Project)?;
        let target_bundle = load_project_sources_with_assets(
            self.root.clone(),
            snapshot.sources.clone(),
            &asset_bytes,
        );
        if target_bundle.revision != target.revision || target_bundle.diagnostics.has_errors() {
            return Err(HistoryError::Corrupt(format!(
                "restore snapshot produced revision {}, expected {}",
                target_bundle.revision, target.revision
            )));
        }
        let publication = Publication {
            origin,
            summary: format!("Restore history entry {target_id}"),
            explanation: explanation.into(),
            restored_from: Some(target_id.to_owned()),
        };
        self.source_transaction(
            &previous,
            &target_bundle,
            publication,
            SourcePublicationMode::Restore,
            |transaction| {
                reconcile_source_set(transaction.root, &snapshot.sources, &previous.sources)?;
                reconcile_asset_set(
                    transaction.root,
                    &self.metadata,
                    &snapshot.assets,
                    transaction.before_asset_files,
                    false,
                )
            },
        )
    }

    fn publish_inner(
        &self,
        bundle: &ProjectBundle,
        publication: Publication,
    ) -> Result<HistoryEntry, HistoryError> {
        self.persist_asset_blobs(&bundle.assets)?;
        let previous_state = self.active_state()?;
        let previous_snapshot = match &previous_state {
            Some(state) => Some(self.snapshot(&state.active_revision)?),
            None => None,
        };
        let snapshot = snapshot_from_bundle(bundle);
        validate_snapshot_integrity(&snapshot)?;
        let manifest = self.persist_snapshot(&snapshot)?;
        let sequence = self.next_sequence()?;
        let id = format!("{sequence:012}");
        let created_at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|error| HistoryError::Clock(error.to_string()))?;
        let git_head = git_head(&self.root);
        let git_branch = git_head
            .as_ref()
            .and_then(|_| git(&self.root, &["symbolic-ref", "--short", "-q", "HEAD"]));
        let entry = HistoryEntry {
            schema_version: HISTORY_SCHEMA,
            id: id.clone(),
            sequence: sequence as u64,
            revision: bundle.revision.clone(),
            created_at,
            origin: publication.origin,
            summary: publication.summary,
            explanation: publication.explanation,
            parent: previous_state
                .as_ref()
                .map(|state| state.active_entry.clone()),
            restored_from: publication.restored_from,
            git_head,
            git_branch,
            git_transition: None,
            changes: summarize_changes(previous_snapshot.as_ref(), &snapshot),
        };
        validate_entry_identity(&entry, &id)?;
        let transaction = self.db.unchecked_transaction()?;
        let existing = self.tree_id(&entry.revision)?;
        let tree = if let Some(tree) = existing {
            let stored = self.tree_manifest(&entry.revision, tree)?;
            if stored.sources != manifest.sources || stored.assets != manifest.assets {
                return Err(HistoryError::Corrupt(format!(
                    "tree {} differs from publication",
                    entry.revision
                )));
            }
            tree
        } else {
            transaction.execute(
                "INSERT INTO trees(revision) VALUES (?)",
                [&entry.revision.0],
            )?;
            let tree = transaction.last_insert_rowid();
            let mut insert = transaction.prepare(
                "INSERT INTO tree_files(tree_id, path, kind, sha256, byte_len) VALUES (?, ?, ?, ?, ?)"
            )?;
            for (kind, files) in [("source", &manifest.sources), ("media", &manifest.assets)] {
                for (path, object) in files {
                    insert.execute(params![
                        tree,
                        path.as_os_str().as_bytes(),
                        kind,
                        object.sha256,
                        object.byte_len as i64
                    ])?;
                }
            }
            tree
        };
        let origin = match entry.origin.kind {
            OriginKind::Human => "human",
            OriginKind::Agent => "agent",
            OriginKind::System => "system",
        };
        transaction.execute(
            "INSERT INTO entries(id, tree_id, parent, restored_from, origin_kind, origin_name,
                                 summary, explanation, created_at, git_head, git_branch)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                sequence,
                tree,
                entry
                    .parent
                    .as_deref()
                    .map(|id| id.parse::<i64>().expect("canonical parent id")),
                entry
                    .restored_from
                    .as_deref()
                    .map(|id| id.parse::<i64>().expect("canonical restore id")),
                origin,
                entry.origin.name,
                entry.summary,
                entry.explanation,
                entry.created_at,
                entry.git_head,
                entry.git_branch
            ],
        )?;
        transaction.execute(
            "INSERT INTO active(singleton, entry_id) VALUES (1, ?)
             ON CONFLICT(singleton) DO UPDATE SET entry_id = excluded.entry_id",
            [sequence],
        )?;
        transaction.commit()?;
        Ok(entry)
    }

    fn validate_publication(
        &self,
        bundle: &ProjectBundle,
        publication: &Publication,
    ) -> Result<(), HistoryError> {
        if bundle.root != self.root {
            return Err(HistoryError::WrongProject);
        }
        let current = load_project(&self.root)?;
        if current.revision != bundle.revision {
            return Err(HistoryError::StaleCandidate {
                expected: bundle.revision.clone(),
                actual: current.revision,
            });
        }
        if bundle.project.is_none() || bundle.diagnostics.has_errors() {
            return Err(HistoryError::InvalidCandidate(
                bundle.diagnostics.as_slice().to_vec(),
            ));
        }
        if publication.origin.name.trim().is_empty() || publication.summary.trim().is_empty() {
            return Err(HistoryError::InvalidProvenance(
                "origin name and summary must not be empty".to_owned(),
            ));
        }
        if publication.origin.kind == OriginKind::Agent && publication.explanation.trim().is_empty()
        {
            return Err(HistoryError::InvalidProvenance(
                "Agent publication requires a non-empty explanation".to_owned(),
            ));
        }
        Ok(())
    }

    fn next_sequence(&self) -> Result<i64, HistoryError> {
        let sequence =
            self.db
                .query_row("SELECT coalesce(max(id), 0) + 1 FROM entries", [], |row| {
                    row.get::<_, i64>(0)
                })?;
        if sequence > 999_999_999_999 {
            return Err(HistoryError::Corrupt("history sequence overflow".into()));
        }
        Ok(sequence)
    }

    fn snapshot(&self, revision: &RevisionId) -> Result<SourceSnapshot, HistoryError> {
        let snapshot = self.snapshot_sources(revision)?;
        self.snapshot_asset_bytes(&snapshot)?;
        Ok(snapshot)
    }

    fn snapshot_sources(&self, revision: &RevisionId) -> Result<SourceSnapshot, HistoryError> {
        validate_revision_id(revision)?;
        let tree = self
            .tree_id(revision)?
            .ok_or_else(|| HistoryError::Corrupt(format!("missing tree {revision}")))?;
        self.tree_manifest(revision, tree)?.load(&self.metadata)
    }

    fn tree_id(&self, revision: &RevisionId) -> Result<Option<i64>, HistoryError> {
        Ok(self
            .db
            .query_row(
                "SELECT id FROM trees WHERE revision = ?",
                [&revision.0],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn tree_manifest(
        &self,
        revision: &RevisionId,
        tree: i64,
    ) -> Result<SnapshotManifest, HistoryError> {
        let mut statement = self
            .db
            .prepare("SELECT path, kind, sha256, byte_len FROM tree_files WHERE tree_id = ?")?;
        let mut rows = statement.query([tree])?;
        let mut manifest = SnapshotManifest {
            revision: revision.clone(),
            sources: BTreeMap::new(),
            assets: BTreeMap::new(),
        };
        while let Some(row) = rows.next()? {
            let path = PathBuf::from(std::ffi::OsString::from_vec(row.get(0)?));
            let files = match row
                .get_ref(1)?
                .as_str()
                .map_err(|_| rusqlite::Error::InvalidQuery)?
            {
                "source" => &mut manifest.sources,
                "media" => &mut manifest.assets,
                _ => return Err(HistoryError::Corrupt("invalid tree file kind".into())),
            };
            files.insert(
                path,
                SnapshotAsset {
                    sha256: row.get(2)?,
                    byte_len: row.get::<_, i64>(3)? as u64,
                },
            );
        }
        Ok(manifest)
    }

    fn persist_snapshot(
        &self,
        snapshot: &SourceSnapshot,
    ) -> Result<SnapshotManifest, HistoryError> {
        let mut sources = BTreeMap::new();
        for (path, text) in &snapshot.sources {
            let object = SnapshotAsset {
                sha256: hash_bytes(text.as_bytes()),
                byte_len: text.len() as u64,
            };
            self.persist_object(&object.sha256, object.byte_len, text.as_bytes())?;
            sources.insert(path.clone(), object);
        }
        Ok(SnapshotManifest {
            revision: snapshot.revision.clone(),
            sources,
            assets: snapshot.assets.clone(),
        })
    }

    fn persist_object(
        &self,
        sha256: &str,
        byte_len: u64,
        bytes: &[u8],
    ) -> Result<(), HistoryError> {
        if bytes.len() as u64 != byte_len || hash_bytes(bytes) != sha256 {
            return Err(HistoryError::Corrupt(format!(
                "object {sha256} does not match its exact-byte identity"
            )));
        }
        let path = object_path(&self.metadata, sha256)?;
        match fs::symlink_metadata(&path) {
            // Objects are immutable: an existing one is only length-checked here, and its
            // exact bytes are verified whenever an operation consumes the snapshot.
            Ok(metadata) if metadata.file_type().is_file() => {
                if metadata.len() != byte_len {
                    return Err(HistoryError::Corrupt(format!(
                        "history object {sha256} is corrupt"
                    )));
                }
            }
            Ok(_) => {
                return Err(HistoryError::Corrupt(format!(
                    "history object {sha256} is not a regular file"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().expect("object fan-out directory");
                if !parent.exists() {
                    create_owned_directory(parent)?;
                    sync_directory(&self.metadata.join("objects"))?;
                }
                write_atomic(&path, bytes)?;
            }
            Err(source) => return Err(HistoryError::Io { path, source }),
        }
        Ok(())
    }

    fn persist_asset_blobs(&self, inventory: &AssetInventory) -> Result<(), HistoryError> {
        for asset in inventory.iter() {
            self.persist_object(asset.sha256(), asset.byte_len(), asset.bytes())?;
        }
        Ok(())
    }

    fn capture_before_asset_files(
        &self,
        before: &ProjectBundle,
        after: &ProjectBundle,
    ) -> Result<BTreeMap<PathBuf, SnapshotAsset>, HistoryError> {
        let mut paths = before
            .assets
            .iter()
            .chain(after.assets.iter())
            .map(|asset| asset.path().to_path_buf())
            .collect::<BTreeSet<_>>();
        for project in [before.project.as_ref(), after.project.as_ref()]
            .into_iter()
            .flatten()
        {
            paths.extend(project.assets.iter().map(|asset| asset.path.clone()));
        }

        let mut captured = BTreeMap::new();
        let mut captured_bytes = 0_u64;
        for relative in paths {
            let bytes = match read_project_asset_bytes(&self.root, &relative) {
                Ok(bytes) => bytes,
                Err(AssetReadError::Unreadable(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(AssetReadError::Unreadable(source)) => {
                    return Err(HistoryError::Io {
                        path: self.root.join(&relative),
                        source,
                    });
                }
                Err(AssetReadError::Unsafe(message)) => {
                    return Err(HistoryError::UnsupportedRestore(format!(
                        "cannot journal media path `{}`: {message}",
                        relative.display()
                    )));
                }
                Err(AssetReadError::TooLarge) => {
                    return Err(HistoryError::UnsupportedRestore(format!(
                        "cannot journal media path `{}` because it exceeds the {MAX_MEDIA_ASSET_BYTES}-byte maximum",
                        relative.display()
                    )));
                }
            };
            if captured.len() == MAX_MEDIA_ASSETS {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "cannot journal more than {MAX_MEDIA_ASSETS} existing media files"
                )));
            }
            let byte_len = bytes.len() as u64;
            captured_bytes = captured_bytes.checked_add(byte_len).ok_or_else(|| {
                HistoryError::UnsupportedRestore("transaction media byte count overflow".to_owned())
            })?;
            if captured_bytes > MAX_PROJECT_MEDIA_BYTES {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "cannot journal more than {MAX_PROJECT_MEDIA_BYTES} media bytes"
                )));
            }
            let identity = SnapshotAsset {
                sha256: hash_bytes(&bytes),
                byte_len,
            };
            self.persist_object(&identity.sha256, identity.byte_len, &bytes)?;
            captured.insert(relative, identity);
        }
        Ok(captured)
    }

    fn snapshot_asset_bytes(
        &self,
        snapshot: &SourceSnapshot,
    ) -> Result<BTreeMap<PathBuf, Vec<u8>>, HistoryError> {
        read_snapshot_asset_bytes(&self.metadata, snapshot)
    }

    /// Runs an edit-specific write inside the complete durable source transaction.
    pub(crate) fn commit_source_transaction<E>(
        &self,
        before: &ProjectBundle,
        after: &ProjectBundle,
        publication: Publication,
        write: impl FnOnce() -> Result<(), E>,
    ) -> Result<HistoryEntry, E>
    where
        E: From<HistoryError>,
    {
        self.source_transaction(
            before,
            after,
            publication,
            SourcePublicationMode::Candidate,
            |_| write(),
        )
    }

    fn source_transaction<E>(
        &self,
        before: &ProjectBundle,
        after: &ProjectBundle,
        publication: Publication,
        publication_mode: SourcePublicationMode,
        write: impl FnOnce(SourceTransactionContext<'_>) -> Result<(), E>,
    ) -> Result<HistoryEntry, E>
    where
        E: From<HistoryError>,
    {
        let before_asset_files = self
            .begin_source_transaction_with_assets(before, after)
            .map_err(E::from)?;
        let operation = (|| -> Result<HistoryEntry, E> {
            write(SourceTransactionContext {
                root: &self.root,
                before_asset_files: &before_asset_files,
            })?;
            match publication_mode {
                SourcePublicationMode::Candidate => {
                    self.publish(after, publication).map_err(E::from)
                }
                SourcePublicationMode::Restore => {
                    let restored = load_project(&self.root)
                        .map_err(|error| E::from(HistoryError::Project(error)))?;
                    if restored.revision != after.revision || restored.diagnostics.has_errors() {
                        return Err(E::from(HistoryError::Corrupt(format!(
                            "restored source produced revision {}, expected {}",
                            restored.revision, after.revision
                        ))));
                    }
                    self.validate_publication(&restored, &publication)
                        .map_err(E::from)?;
                    self.publish_inner(&restored, publication).map_err(E::from)
                }
            }
        })();
        match operation {
            Ok(entry) => {
                self.finish_source_transaction().map_err(E::from)?;
                Ok(entry)
            }
            Err(error) => {
                if let Err(rollback) = self.abort_source_transaction() {
                    return Err(E::from(rollback));
                }
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn begin_source_transaction(
        &self,
        before: &ProjectBundle,
        after: &ProjectBundle,
    ) -> Result<(), HistoryError> {
        self.begin_source_transaction_with_assets(before, after)
            .map(drop)
    }

    fn begin_source_transaction_with_assets(
        &self,
        before: &ProjectBundle,
        after: &ProjectBundle,
    ) -> Result<BTreeMap<PathBuf, SnapshotAsset>, HistoryError> {
        if self.pending_source_transaction()?.is_some() {
            return Err(HistoryError::Corrupt(
                "a prior source transaction was not recovered".into(),
            ));
        }
        self.persist_asset_blobs(&before.assets)?;
        self.persist_asset_blobs(&after.assets)?;
        let before_asset_files = self.capture_before_asset_files(before, after)?;
        let before = snapshot_from_bundle(before);
        let after = snapshot_from_bundle(after);
        validate_transaction_snapshot(&self.metadata, &before, &before_asset_files)?;
        validate_transaction_snapshot(&self.metadata, &after, &after.assets)?;
        let transaction = SourceTransaction {
            previous_active_entry: self.active_state()?.map(|state| state.active_entry),
            before: self.persist_snapshot(&before)?,
            after: self.persist_snapshot(&after)?,
            before_asset_files: before_asset_files.clone(),
        };
        self.db.execute(
            "INSERT INTO source_transaction(singleton, journal) VALUES (1, ?)",
            [serde_json::to_vec(&transaction).map_err(HistoryError::Json)?],
        )?;
        Ok(before_asset_files)
    }

    fn finish_source_transaction(&self) -> Result<(), HistoryError> {
        self.clear_source_transaction()
    }

    fn pending_source_transaction(&self) -> Result<Option<SourceTransaction>, HistoryError> {
        let journal: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT journal FROM source_transaction WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        journal
            .map(|bytes| serde_json::from_slice(&bytes).map_err(HistoryError::Json))
            .transpose()
    }

    fn abort_source_transaction(&self) -> Result<(), HistoryError> {
        self.recover_source_transaction()
    }

    fn recover_source_transaction(&self) -> Result<(), HistoryError> {
        let Some(transaction) = self.pending_source_transaction()? else {
            return Ok(());
        };
        let active = self.active_state()?;
        let committed_after = active.as_ref().is_some_and(|state| {
            state.active_revision == transaction.after.revision
                && Some(state.active_entry.as_str()) != transaction.previous_active_entry.as_deref()
        });
        let before = transaction.before.load(&self.metadata)?;
        let after = transaction.after.load(&self.metadata)?;
        let (target, other, target_assets, other_assets) = if committed_after {
            (
                &after,
                &before,
                &after.assets,
                &transaction.before_asset_files,
            )
        } else {
            (
                &before,
                &after,
                &transaction.before_asset_files,
                &after.assets,
            )
        };
        validate_transaction_snapshot(&self.metadata, target, target_assets)?;
        reconcile_interrupted_source_set(&self.root, &target.sources, &other.sources)?;
        reconcile_asset_set(
            &self.root,
            &self.metadata,
            target_assets,
            other_assets,
            true,
        )?;
        self.clear_source_transaction()
    }

    fn clear_source_transaction(&self) -> Result<(), HistoryError> {
        self.db
            .execute("DELETE FROM source_transaction WHERE singleton = 1", [])?;
        Ok(())
    }

    // Requires the store's exclusive lock. Recovery runs before open returns.
    #[allow(dead_code)]
    fn gc(&self) -> Result<usize, HistoryError> {
        if self.pending_source_transaction()?.is_some() {
            return Err(HistoryError::Corrupt(
                "cannot collect during a source transaction".into(),
            ));
        }
        let mut statement = self.db.prepare("SELECT DISTINCT sha256 FROM tree_files")?;
        let referenced = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        let objects = self.metadata.join("objects");
        let mut removed = 0;
        for fanout in storage_io(&objects, fs::read_dir(&objects))? {
            let fanout = storage_io(&objects, fanout)?;
            let directory = fanout.path();
            if !storage_io(&directory, fanout.file_type())?.is_dir() {
                continue;
            }
            for file in storage_io(&directory, fs::read_dir(&directory))? {
                let file = storage_io(&directory, file)?;
                let digest = format!(
                    "{}{}",
                    fanout.file_name().to_string_lossy(),
                    file.file_name().to_string_lossy()
                );
                if fanout.file_name().len() == 2
                    && valid_sha256(&digest)
                    && !referenced.contains(&digest)
                    && storage_io(&file.path(), file.file_type())?.is_file()
                {
                    storage_io(&file.path(), fs::remove_file(file.path()))?;
                    removed += 1;
                }
            }
            sync_directory(&directory)?;
        }
        Ok(removed)
    }
}

impl SnapshotManifest {
    fn load(self, metadata: &Path) -> Result<SourceSnapshot, HistoryError> {
        validate_asset_manifest(&self.assets)?;
        let mut sources = BTreeMap::new();
        let mut total = 0u64;
        for (path, object) in self.sources {
            if !safe_source_path(&path)
                || object.byte_len > MAX_SOURCE_BYTES
                || object.byte_len > MAX_PROJECT_SOURCE_BYTES as u64 - total
            {
                return Err(HistoryError::Corrupt(format!(
                    "invalid source object for {}",
                    path.display()
                )));
            }
            total += object.byte_len;
            let bytes = read_object(metadata, &object)?;
            let text = String::from_utf8(bytes).map_err(|_| {
                HistoryError::Corrupt(format!("source {} is not UTF-8", path.display()))
            })?;
            sources.insert(path, text);
        }
        let snapshot = SourceSnapshot {
            schema_version: HISTORY_SCHEMA,
            revision: self.revision,
            sources,
            assets: self.assets,
        };
        validate_snapshot_integrity(&snapshot)?;
        Ok(snapshot)
    }
}

fn snapshot_from_bundle(bundle: &ProjectBundle) -> SourceSnapshot {
    SourceSnapshot {
        schema_version: HISTORY_SCHEMA,
        revision: bundle.revision.clone(),
        sources: bundle.sources.clone(),
        assets: snapshot_assets(&bundle.assets),
    }
}

/// Records which Project owns a store, so a `CRUMP_HISTORY_DIR` (even one exported globally,
/// or pointed at another Project's `.crump/`) can never mix two Projects' histories.
///
/// A default store lives inside its Project, so its location proves ownership: opening it
/// rebinds to the current root, which keeps moved or copied Projects working and revokes any
/// override that pointed at it from elsewhere. An overridden store must already belong to
/// this Project, or be brand new.
fn bind_store(
    db: &Connection,
    root: &Path,
    metadata: &Path,
    default_location: bool,
) -> Result<(), HistoryError> {
    let root_bytes = root.as_os_str().as_bytes();
    let bound: Option<Vec<u8>> = db
        .query_row(
            "SELECT project_root FROM store_binding WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match bound {
        Some(bound) if bound == root_bytes => Ok(()),
        Some(_) if default_location => {
            db.execute(
                "UPDATE store_binding SET project_root = ? WHERE singleton = 1",
                [root_bytes],
            )?;
            Ok(())
        }
        Some(bound) => Err(HistoryError::Corrupt(format!(
            "history store {} belongs to Project {}; point CRUMP_HISTORY_DIR at a separate directory for {}",
            metadata.display(),
            Path::new(std::ffi::OsStr::from_bytes(&bound)).display(),
            root.display()
        ))),
        None => {
            let populated: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM entries)", [], |row| row.get(0))?;
            if populated && !default_location {
                return Err(HistoryError::Corrupt(format!(
                    "history store {} has entries but no owning Project; it cannot be adopted through CRUMP_HISTORY_DIR",
                    metadata.display()
                )));
            }
            db.execute(
                "INSERT INTO store_binding(singleton, project_root) VALUES (1, ?)",
                [root_bytes],
            )?;
            Ok(())
        }
    }
}

pub(crate) fn history_directory(root: &Path) -> PathBuf {
    std::env::var_os("CRUMP_HISTORY_DIR").map_or_else(|| root.join(METADATA_DIR), PathBuf::from)
}

fn storage_io<T>(path: &Path, result: std::io::Result<T>) -> Result<T, HistoryError> {
    result.map_err(|source| HistoryError::Io {
        path: path.to_owned(),
        source,
    })
}

fn create_directory(path: &Path) -> Result<(), HistoryError> {
    storage_io(path, fs::create_dir_all(path))
}

fn ensure_storage_type(
    path: &Path,
    allowed: impl FnOnce(fs::FileType) -> bool,
) -> Result<(), HistoryError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if allowed(metadata.file_type()) => Ok(()),
        Ok(_) => Err(HistoryError::Corrupt(format!(
            "unsafe history storage path {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(HistoryError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

fn create_owned_directory(path: &Path) -> Result<(), HistoryError> {
    ensure_storage_type(path, |kind| kind.is_dir())?;
    create_directory(path)
}

fn object_path(metadata: &Path, digest: &str) -> Result<PathBuf, HistoryError> {
    if !valid_sha256(digest) {
        return Err(HistoryError::Corrupt(format!(
            "invalid object digest {digest}"
        )));
    }
    let objects = metadata.join("objects");
    ensure_storage_type(&objects, |kind| kind.is_dir())?;
    let (fanout, filename) = digest.split_at(2);
    let directory = objects.join(fanout);
    ensure_storage_type(&directory, |kind| kind.is_dir())?;
    Ok(directory.join(filename))
}

fn valid_entry_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|byte| byte.is_ascii_digit()) && id != "000000000000"
}

fn validate_revision_id(revision: &RevisionId) -> Result<(), HistoryError> {
    if revision.0.len() == 64
        && revision
            .0
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(HistoryError::Corrupt(format!(
            "invalid Revision ID `{revision}`"
        )))
    }
}

fn validate_entry_identity(entry: &HistoryEntry, expected_id: &str) -> Result<(), HistoryError> {
    if entry.schema_version != HISTORY_SCHEMA || entry.id != expected_id {
        return Err(HistoryError::Corrupt(format!(
            "history entry `{expected_id}` has invalid identity or schema"
        )));
    }
    let expected_sequence = expected_id.parse::<u64>().map_err(|_| {
        HistoryError::Corrupt(format!("history entry `{expected_id}` is not numeric"))
    })?;
    if entry.sequence != expected_sequence {
        return Err(HistoryError::Corrupt(format!(
            "history entry `{expected_id}` has sequence {}",
            entry.sequence
        )));
    }
    validate_revision_id(&entry.revision)?;
    for relation in [entry.parent.as_deref(), entry.restored_from.as_deref()]
        .into_iter()
        .flatten()
    {
        if !valid_entry_id(relation) || relation >= expected_id {
            return Err(HistoryError::Corrupt(format!(
                "history entry `{expected_id}` has invalid prior entry `{relation}`"
            )));
        }
    }
    Ok(())
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, HistoryError> {
    match read_regular_asset_bytes(path) {
        Ok(bytes) => Ok(bytes),
        Err(AssetReadError::Unsafe(message)) => Err(HistoryError::Corrupt(format!(
            "history object `{}` is unsafe: {message}",
            path.display()
        ))),
        Err(AssetReadError::TooLarge) => Err(HistoryError::Corrupt(format!(
            "history object `{}` exceeds the {MAX_MEDIA_ASSET_BYTES}-byte maximum",
            path.display()
        ))),
        Err(AssetReadError::Unreadable(source)) => Err(HistoryError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn validate_asset_manifest(assets: &BTreeMap<PathBuf, SnapshotAsset>) -> Result<(), HistoryError> {
    if assets.len() > MAX_MEDIA_ASSETS {
        return Err(HistoryError::Corrupt(format!(
            "asset manifest contains {} files; maximum is {MAX_MEDIA_ASSETS}",
            assets.len()
        )));
    }
    let mut total_bytes = 0_u64;
    for (path, asset) in assets {
        if !valid_asset_path(path) || !valid_sha256(&asset.sha256) {
            return Err(HistoryError::Corrupt(format!(
                "asset manifest contains invalid identity `{}`",
                path.display()
            )));
        }
        if asset.byte_len > MAX_MEDIA_ASSET_BYTES {
            return Err(HistoryError::Corrupt(format!(
                "asset manifest file `{}` exceeds the per-file size limit",
                path.display()
            )));
        }
        total_bytes = total_bytes
            .checked_add(asset.byte_len)
            .ok_or_else(|| HistoryError::Corrupt("asset byte count overflow".to_owned()))?;
    }
    if total_bytes > MAX_PROJECT_MEDIA_BYTES {
        return Err(HistoryError::Corrupt(
            "asset manifest exceeds the Project media size limit".to_owned(),
        ));
    }
    Ok(())
}

fn read_asset_manifest_bytes(
    metadata: &Path,
    assets: &BTreeMap<PathBuf, SnapshotAsset>,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, HistoryError> {
    validate_asset_manifest(assets)?;
    let mut bytes = BTreeMap::new();
    for (relative, asset) in assets {
        let content = read_object(metadata, asset)?;
        bytes.insert(relative.clone(), content);
    }
    Ok(bytes)
}

fn read_snapshot_asset_bytes(
    metadata: &Path,
    snapshot: &SourceSnapshot,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, HistoryError> {
    read_asset_manifest_bytes(metadata, &snapshot.assets)
}

fn snapshot_assets(inventory: &AssetInventory) -> BTreeMap<PathBuf, SnapshotAsset> {
    inventory
        .iter()
        .map(|asset| {
            (
                asset.path().to_path_buf(),
                SnapshotAsset {
                    sha256: asset.sha256().to_owned(),
                    byte_len: asset.byte_len(),
                },
            )
        })
        .collect()
}

fn safe_source_path(path: &Path) -> bool {
    if path == Path::new(PROJECT_FILE) {
        return true;
    }
    let reserved_metadata = matches!(
        path.components().next(),
        Some(Component::Normal(component)) if component == METADATA_DIR
    );
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && !reserved_metadata
        && path.extension().and_then(|extension| extension.to_str()) == Some("crump")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn validate_snapshot_integrity(snapshot: &SourceSnapshot) -> Result<(), HistoryError> {
    if snapshot.schema_version != HISTORY_SCHEMA {
        return Err(HistoryError::Corrupt(
            "source snapshot has an unsupported schema".to_owned(),
        ));
    }
    validate_revision_id(&snapshot.revision)?;
    if !snapshot.sources.contains_key(Path::new(PROJECT_FILE)) {
        return Err(HistoryError::Corrupt(
            "source snapshot is missing `project.crump`".to_owned(),
        ));
    }
    let mut total_bytes = 0usize;
    for (path, source) in &snapshot.sources {
        if !safe_source_path(path) {
            return Err(HistoryError::Corrupt(format!(
                "source snapshot contains unsafe path `{}`",
                path.display()
            )));
        }
        if source.len() as u64 > MAX_SOURCE_BYTES {
            return Err(HistoryError::Corrupt(format!(
                "snapshot source `{}` exceeds the per-file size limit",
                path.display()
            )));
        }
        total_bytes = total_bytes.checked_add(source.len()).ok_or_else(|| {
            HistoryError::Corrupt("source snapshot byte count overflow".to_owned())
        })?;
    }
    if total_bytes > MAX_PROJECT_SOURCE_BYTES {
        return Err(HistoryError::Corrupt(
            "source snapshot exceeds the Project size limit".to_owned(),
        ));
    }
    if snapshot.assets.len() > MAX_MEDIA_ASSETS {
        return Err(HistoryError::Corrupt(format!(
            "source snapshot declares {} media assets; maximum is {MAX_MEDIA_ASSETS}",
            snapshot.assets.len()
        )));
    }
    let mut media_bytes = 0_u64;
    for (path, asset) in &snapshot.assets {
        if !valid_asset_path(path) || !valid_sha256(&asset.sha256) {
            return Err(HistoryError::Corrupt(format!(
                "source snapshot contains invalid asset identity `{}`",
                path.display()
            )));
        }
        if asset.byte_len > MAX_MEDIA_ASSET_BYTES {
            return Err(HistoryError::Corrupt(format!(
                "snapshot asset `{}` exceeds the per-file size limit",
                path.display()
            )));
        }
        media_bytes = media_bytes
            .checked_add(asset.byte_len)
            .ok_or_else(|| HistoryError::Corrupt("asset byte count overflow".to_owned()))?;
    }
    if media_bytes > MAX_PROJECT_MEDIA_BYTES {
        return Err(HistoryError::Corrupt(
            "source snapshot exceeds the Project media size limit".to_owned(),
        ));
    }
    let actual = hash_project_identity(
        &snapshot.sources,
        snapshot
            .assets
            .iter()
            .map(|(path, asset)| (path.as_path(), asset.sha256.as_str(), asset.byte_len)),
    );
    if actual != snapshot.revision {
        return Err(HistoryError::Corrupt(format!(
            "source snapshot identity mismatch: expected {}, found {actual}",
            snapshot.revision
        )));
    }
    Ok(())
}

fn summarize_changes(before: Option<&SourceSnapshot>, after: &SourceSnapshot) -> Vec<SourceChange> {
    let empty_sources = BTreeMap::new();
    let before_sources = before.map_or(&empty_sources, |snapshot| &snapshot.sources);
    let source_paths: BTreeSet<_> = before_sources
        .keys()
        .chain(after.sources.keys())
        .cloned()
        .collect();
    let mut changes = source_paths
        .into_iter()
        .filter_map(|path| {
            let before = before_sources.get(&path);
            let after = after.sources.get(&path);
            if before == after {
                return None;
            }
            let kind = match (before, after) {
                (None, Some(_)) => SourceChangeKind::Added,
                (Some(_), None) => SourceChangeKind::Removed,
                (Some(_), Some(_)) => SourceChangeKind::Modified,
                (None, None) => return None,
            };
            Some(SourceChange {
                path,
                kind,
                before_sha256: before.map(|source| hash_bytes(source.as_bytes())),
                after_sha256: after.map(|source| hash_bytes(source.as_bytes())),
                changed_lines: changed_line_count(
                    before.map(String::as_str).unwrap_or(""),
                    after.map(String::as_str).unwrap_or(""),
                ),
            })
        })
        .collect::<Vec<_>>();

    let empty_assets = BTreeMap::new();
    let before_assets = before.map_or(&empty_assets, |snapshot| &snapshot.assets);
    let asset_paths: BTreeSet<_> = before_assets
        .keys()
        .chain(after.assets.keys())
        .cloned()
        .collect();
    changes.extend(asset_paths.into_iter().filter_map(|path| {
        let before = before_assets.get(&path);
        let after = after.assets.get(&path);
        if before == after {
            return None;
        }
        let kind = match (before, after) {
            (None, Some(_)) => SourceChangeKind::Added,
            (Some(_), None) => SourceChangeKind::Removed,
            (Some(_), Some(_)) => SourceChangeKind::Modified,
            (None, None) => return None,
        };
        Some(SourceChange {
            path,
            kind,
            before_sha256: before.map(|asset| asset.sha256.clone()),
            after_sha256: after.map(|asset| asset.sha256.clone()),
            changed_lines: 0,
        })
    }));
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    changes
}

fn changed_line_count(before: &str, after: &str) -> usize {
    TextDiff::from_lines(before, after)
        .iter_all_changes()
        .filter(|change| change.tag() != ChangeTag::Equal)
        .count()
}

fn diff_snapshots(before: Option<&SourceSnapshot>, after: &SourceSnapshot) -> String {
    let empty_sources = BTreeMap::new();
    let before_sources = before.map_or(&empty_sources, |snapshot| &snapshot.sources);
    let paths: BTreeSet<_> = before_sources
        .keys()
        .chain(after.sources.keys())
        .cloned()
        .collect();
    let mut output = String::new();
    for path in paths {
        let old = before_sources.get(&path).map(String::as_str).unwrap_or("");
        let new = after.sources.get(&path).map(String::as_str).unwrap_or("");
        if old == new {
            continue;
        }
        output.push_str(
            &TextDiff::from_lines(old, new)
                .unified_diff()
                .header(
                    &format!("a/{}", path.display()),
                    &format!("b/{}", path.display()),
                )
                .to_string(),
        );
    }

    let empty_assets = BTreeMap::new();
    let before_assets = before.map_or(&empty_assets, |snapshot| &snapshot.assets);
    let asset_paths: BTreeSet<_> = before_assets
        .keys()
        .chain(after.assets.keys())
        .cloned()
        .collect();
    for path in asset_paths {
        let old = before_assets.get(&path);
        let new = after.assets.get(&path);
        if old == new {
            continue;
        }
        let identity = |asset: Option<&SnapshotAsset>| {
            asset.map_or_else(
                || "absent".to_owned(),
                |asset| format!("sha256 {} ({} bytes)", asset.sha256, asset.byte_len),
            )
        };
        output.push_str(&format!(
            "binary {}: {} -> {}\n",
            path.display(),
            identity(old),
            identity(new)
        ));
    }
    output
}

fn validate_transaction_snapshot(
    metadata: &Path,
    snapshot: &SourceSnapshot,
    materialized_assets: &BTreeMap<PathBuf, SnapshotAsset>,
) -> Result<(), HistoryError> {
    validate_snapshot_integrity(snapshot)?;
    read_asset_manifest_bytes(metadata, materialized_assets)?;
    Ok(())
}

fn reconcile_interrupted_source_set(
    root: &Path,
    target: &BTreeMap<PathBuf, String>,
    other: &BTreeMap<PathBuf, String>,
) -> Result<(), HistoryError> {
    let paths: BTreeSet<_> = target.keys().chain(other.keys()).cloned().collect();
    validate_transaction_paths(&paths)?;
    for relative in paths {
        let path = root.join(&relative);
        ensure_transaction_parent(root, &path)?;
        remove_atomic_temporary_files(&path)?;
        let current = match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => return Err(HistoryError::Io { path, source }),
        };
        let target_bytes = target.get(&relative).map(|source| source.as_bytes());
        let other_bytes = other.get(&relative).map(|source| source.as_bytes());
        if current.as_deref() == target_bytes || current.as_deref() != other_bytes {
            continue;
        }
        match target_bytes {
            Some(bytes) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|source| HistoryError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                write_atomic(&path, bytes)?;
            }
            None => {
                fs::remove_file(&path).map_err(|source| HistoryError::Io {
                    path: path.clone(),
                    source,
                })?;
                if let Some(parent) = path.parent() {
                    sync_directory(parent)?;
                }
            }
        }
    }
    Ok(())
}

fn reconcile_asset_set(
    root: &Path,
    metadata: &Path,
    target: &BTreeMap<PathBuf, SnapshotAsset>,
    other: &BTreeMap<PathBuf, SnapshotAsset>,
    interrupted: bool,
) -> Result<(), HistoryError> {
    let paths: BTreeSet<_> = target.keys().chain(other.keys()).cloned().collect();
    for relative in &paths {
        if !valid_asset_path(relative) {
            return Err(HistoryError::UnsupportedRestore(format!(
                "cannot transactionally write media path `{}`",
                relative.display()
            )));
        }
    }
    for relative in paths {
        let path = root.join(&relative);
        ensure_transaction_parent(root, &path)?;
        remove_atomic_temporary_files(&path)?;
        let current = match read_project_asset_bytes(root, &relative) {
            Ok(bytes) => Some(bytes),
            Err(AssetReadError::Unreadable(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(AssetReadError::Unreadable(source)) => {
                return Err(HistoryError::Io {
                    path: path.clone(),
                    source,
                });
            }
            Err(AssetReadError::Unsafe(message)) if interrupted => {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "cannot recover media path `{}` safely: {message}",
                    relative.display()
                )));
            }
            Err(AssetReadError::TooLarge) if interrupted => {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "cannot recover media path `{}` safely because it exceeds the {MAX_MEDIA_ASSET_BYTES}-byte maximum",
                    relative.display()
                )));
            }
            Err(AssetReadError::Unsafe(_) | AssetReadError::TooLarge) => Some(Vec::new()),
        };
        let target_bytes = target
            .get(&relative)
            .map(|asset| read_object(metadata, asset))
            .transpose()?;
        let other_bytes = other
            .get(&relative)
            .map(|asset| read_object(metadata, asset))
            .transpose()?;
        if interrupted
            && (current.as_deref() == target_bytes.as_deref()
                || current.as_deref() != other_bytes.as_deref())
        {
            continue;
        }
        match target_bytes {
            Some(bytes) => write_atomic(&path, &bytes)?,
            None if current.is_some() => {
                fs::remove_file(&path).map_err(|source| HistoryError::Io {
                    path: path.clone(),
                    source,
                })?;
                if let Some(parent) = path.parent() {
                    sync_directory(parent)?;
                }
            }
            None => {}
        }
    }
    Ok(())
}

fn read_object(metadata: &Path, asset: &SnapshotAsset) -> Result<Vec<u8>, HistoryError> {
    let path = object_path(metadata, &asset.sha256)?;
    let bytes = read_regular_file(&path)?;
    if bytes.len() as u64 != asset.byte_len || hash_bytes(&bytes) != asset.sha256 {
        return Err(HistoryError::Corrupt(format!(
            "history object {} is corrupt",
            asset.sha256
        )));
    }
    Ok(bytes)
}

fn validate_transaction_paths(paths: &BTreeSet<PathBuf>) -> Result<(), HistoryError> {
    for relative in paths {
        if !safe_source_path(relative) {
            return Err(HistoryError::UnsupportedRestore(format!(
                "cannot transactionally write source path `{}`",
                relative.display()
            )));
        }
    }
    Ok(())
}

fn reconcile_source_set(
    root: &Path,
    target: &BTreeMap<PathBuf, String>,
    other: &BTreeMap<PathBuf, String>,
) -> Result<(), HistoryError> {
    let paths: BTreeSet<_> = target.keys().chain(other.keys()).cloned().collect();
    validate_transaction_paths(&paths)?;
    for relative in paths {
        let path = root.join(&relative);
        ensure_transaction_parent(root, &path)?;
        remove_atomic_temporary_files(&path)?;
        if let Some(source) = target.get(&relative) {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|source| HistoryError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            write_atomic(&path, source.as_bytes())?;
        } else if path.exists() {
            fs::remove_file(&path).map_err(|source| HistoryError::Io {
                path: path.clone(),
                source,
            })?;
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_transaction_parent(root: &Path, path: &Path) -> Result<(), HistoryError> {
    transaction_parent(root, path, false)
}

pub(crate) fn ensure_transaction_parent(root: &Path, path: &Path) -> Result<(), HistoryError> {
    transaction_parent(root, path, true)
}

fn transaction_parent(root: &Path, path: &Path, create_missing: bool) -> Result<(), HistoryError> {
    let parent = path
        .parent()
        .ok_or_else(|| HistoryError::Corrupt(format!("path {} has no parent", path.display())))?;
    let relative_parent = parent.strip_prefix(root).map_err(|_| {
        HistoryError::UnsupportedRestore(format!(
            "transaction path `{}` is outside the Project",
            path.display()
        ))
    })?;
    let mut current = root.to_path_buf();
    for component in relative_parent.components() {
        let Component::Normal(component) = component else {
            return Err(HistoryError::UnsupportedRestore(format!(
                "transaction parent `{}` is not normalized",
                parent.display()
            )));
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "transaction parent `{}` traverses a symbolic link",
                    current.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(HistoryError::UnsupportedRestore(format!(
                    "transaction parent `{}` is not a directory",
                    current.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create_missing => {
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| HistoryError::Io {
                    path: current.clone(),
                    source,
                })?;
                if let Some(created_parent) = current.parent() {
                    sync_directory(created_parent)?;
                }
            }
            Err(source) => {
                return Err(HistoryError::Io {
                    path: current.clone(),
                    source,
                });
            }
        }
    }
    Ok(())
}

fn remove_atomic_temporary_files(path: &Path) -> Result<(), HistoryError> {
    let parent = path
        .parent()
        .ok_or_else(|| HistoryError::Corrupt(format!("path {} has no parent", path.display())))?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            HistoryError::UnsupportedRestore("source filename is not UTF-8".to_owned())
        })?;
    let prefix = format!(".{filename}.tmp-");
    for item in fs::read_dir(parent).map_err(|source| HistoryError::Io {
        path: parent.to_path_buf(),
        source,
    })? {
        let item = item.map_err(|source| HistoryError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        if item.file_name().to_string_lossy().starts_with(&prefix) {
            let temporary = item.path();
            if item
                .file_type()
                .map_err(|source| HistoryError::Io {
                    path: temporary.clone(),
                    source,
                })?
                .is_dir()
            {
                return Err(HistoryError::Corrupt(format!(
                    "temporary source path `{}` is unexpectedly a directory",
                    temporary.display()
                )));
            }
            fs::remove_file(&temporary).map_err(|source| HistoryError::Io {
                path: temporary,
                source,
            })?;
        }
    }
    sync_directory(parent)
}

/// Atomically replaces one file and synchronizes its containing directory.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), HistoryError> {
    let parent = path
        .parent()
        .ok_or_else(|| HistoryError::Corrupt(format!("path {} has no parent", path.display())))?;
    fs::create_dir_all(parent).map_err(|source| HistoryError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("crump");
    let temporary = parent.join(format!(".{filename}.tmp-{}-{counter}", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|source| HistoryError::Io {
                path: temporary.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| HistoryError::Io {
            path: temporary.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| HistoryError::Io {
            path: temporary.clone(),
            source,
        })?;
        fs::rename(&temporary, path).map_err(|source| HistoryError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Atomically creates one file without replacing an existing destination.
pub(crate) fn write_new_atomic(path: &Path, bytes: &[u8]) -> Result<(), HistoryError> {
    let parent = path
        .parent()
        .ok_or_else(|| HistoryError::Corrupt(format!("path {} has no parent", path.display())))?;
    fs::create_dir_all(parent).map_err(|source| HistoryError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("crump");
    let temporary = parent.join(format!(".{filename}.tmp-{}-{counter}", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|source| HistoryError::Io {
                path: temporary.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| HistoryError::Io {
            path: temporary.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| HistoryError::Io {
            path: temporary.clone(),
            source,
        })?;
        fs::hard_link(&temporary, path).map_err(|source| HistoryError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        fs::remove_file(&temporary).map_err(|source| HistoryError::Io {
            path: temporary.clone(),
            source,
        })?;
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn sync_directory(path: &Path) -> Result<(), HistoryError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| HistoryError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Persistent-history failures.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// Filesystem operation failed.
    #[error("history I/O failed at {}: {source}", path.display())]
    Io {
        /// Affected path.
        path: PathBuf,
        /// Operating-system error.
        source: std::io::Error,
    },
    /// SQLite storage operation failed.
    #[error("history database: {0}")]
    Database(#[from] rusqlite::Error),
    /// Source recovery journal was malformed.
    #[error("history metadata is invalid: {0}")]
    Json(serde_json::Error),
    /// Current Candidate cannot publish.
    #[error("Candidate Revision is invalid")]
    InvalidCandidate(Vec<Diagnostic>),
    /// Publication provenance was incomplete.
    #[error("invalid publication provenance: {0}")]
    InvalidProvenance(String),
    /// Bundle belongs to another Project root.
    #[error("Candidate Revision belongs to another Project")]
    WrongProject,
    /// Source changed after the publication caller loaded its Candidate.
    #[error("stale Candidate Revision: expected {expected}, found {actual}")]
    StaleCandidate {
        /// Revision the caller intended to publish.
        expected: RevisionId,
        /// Revision now present on disk.
        actual: RevisionId,
    },
    /// Candidate is already the exact Active Revision.
    #[error("Revision {0} is already Active")]
    AlreadyActive(RevisionId),
    /// Entry does not exist or was never committed.
    #[error("unknown Project History Entry `{0}`")]
    UnknownEntry(String),
    /// Metadata failed an identity or ordering invariant.
    #[error("Project History is corrupt: {0}")]
    Corrupt(String),
    /// Source restoration is intentionally unsupported for unsafe shared paths.
    #[error("cannot restore this entry: {0}")]
    UnsupportedRestore(String),
    /// Project loading failed.
    #[error(transparent)]
    Project(#[from] crate::project::ProjectIoError),
    /// Wall-clock formatting failed.
    #[error("could not record history time: {0}")]
    Clock(String),
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn write_test_wav(path: &Path, samples: &[i16]) -> Vec<u8> {
        fs::create_dir_all(path.parent().expect("media parent")).expect("media directory");
        let mut writer = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .expect("WAV writer");
        for sample in samples {
            writer.write_sample(*sample).expect("sample");
        }
        writer.finalize().expect("finalize");
        fs::read(path).expect("WAV bytes")
    }

    fn source_with_asset(bytes: &[u8]) -> String {
        SOURCE.replacen(
            "  song {",
            &format!(
                "  asset voice \"Voice\" wav \"media/voice.wav\" sha256 \"{}\"\n  song {{",
                hash_bytes(bytes)
            ),
            1,
        )
    }

    fn bundle_with_asset(before: &ProjectBundle, bytes: &[u8]) -> ProjectBundle {
        let mut sources = before.sources.clone();
        sources.insert(PathBuf::from(PROJECT_FILE), source_with_asset(bytes));
        let assets = BTreeMap::from([(PathBuf::from("media/voice.wav"), bytes.to_vec())]);
        load_project_sources_with_assets(before.root.clone(), sources, &assets)
    }

    const SOURCE: &str = r#"crump 1
project "History" {
  id history
  seed 1
  sample_rate 48000
  render_tail 1s
  song {
    tempo 120bpm
    meter 4/4
    end 1bar
    instrument drums "Drums" stock_drums {
      polyphony 8
      parameter tone "Tone" ratio 0 1 0.5 0.5
      faceplate {
        control tone "Tone" "Percussion brightness" maps tone
      }
    }
    pattern beat 1bar {
      hit 0beat kick 1
    }
    track drums-track "Drums" instrument drums level -6db pan 0 {
      clip beat-clip pattern beat start 0bar duration 1bar mode once
    }
  }
}
"#;

    #[test]
    fn active_history_owns_and_restores_exact_media_bytes() {
        let directory = tempdir().expect("Project root");
        let wav = directory.path().join("media/voice.wav");
        let first_bytes = write_test_wav(&wav, &[0, 100, -100]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&first_bytes),
        )
        .expect("source");
        let first = load_project(directory.path()).expect("first Candidate");
        assert!(!first.diagnostics.has_errors());
        let store = HistoryStore::open(directory.path()).expect("History");
        let first_entry = store
            .publish(
                &first,
                Publication::new(ChangeOrigin::system("test"), "First media", "bootstrap"),
            )
            .expect("publish first");

        let second_bytes = write_test_wav(&wav, &[0, 200, -200, 50]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&second_bytes),
        )
        .expect("source");
        let second = load_project(directory.path()).expect("second Candidate");
        let second_entry = store
            .publish(
                &second,
                Publication::new(ChangeOrigin::human("test"), "Second media", "replace"),
            )
            .expect("publish second");
        assert!(
            second_entry
                .changes
                .iter()
                .any(|change| change.path == Path::new("media/voice.wav")
                    && change.kind == SourceChangeKind::Modified
                    && change.changed_lines == 0)
        );
        let diff = store.diff(&second_entry.id).expect("binary diff");
        assert!(diff.contains("binary media/voice.wav: sha256"));
        assert!(diff.contains("bytes) -> sha256"));

        fs::remove_file(&wav).expect("remove mutable Candidate media");
        let active = store
            .active_bundle()
            .expect("Active bundle")
            .expect("Active state");
        assert_eq!(
            active.assets.get("voice").expect("Active asset").bytes(),
            second_bytes
        );

        store
            .restore(
                &first_entry.id,
                ChangeOrigin::human("test"),
                "Restore exact first media",
            )
            .expect("restore");
        assert_eq!(fs::read(&wav).expect("restored WAV"), first_bytes);
        let restored = store
            .active_bundle()
            .expect("restored bundle")
            .expect("restored Active");
        assert_eq!(
            restored
                .assets
                .get("voice")
                .expect("restored asset")
                .bytes(),
            first_bytes
        );
    }

    #[test]
    fn asset_mutation_after_load_is_a_stale_publication() {
        let directory = tempdir().expect("Project root");
        let wav = directory.path().join("media/voice.wav");
        let original = write_test_wav(&wav, &[0, 100]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&original),
        )
        .expect("source");
        let loaded = load_project(directory.path()).expect("Candidate");
        let store = HistoryStore::open(directory.path()).expect("History");
        write_test_wav(&wav, &[0, 200]);
        assert!(matches!(
            store.publish(
                &loaded,
                Publication::new(ChangeOrigin::human("test"), "Stale", "mutated media")
            ),
            Err(HistoryError::StaleCandidate { .. })
        ));
    }

    #[test]
    fn tampered_history_asset_blob_is_rejected() {
        let directory = tempdir().expect("Project root");
        let wav = directory.path().join("media/voice.wav");
        let bytes = write_test_wav(&wav, &[0, 100]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&bytes),
        )
        .expect("source");
        let loaded = load_project(directory.path()).expect("Candidate");
        let digest = hash_bytes(&bytes);
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &loaded,
                Publication::new(ChangeOrigin::system("test"), "Media", "bootstrap"),
            )
            .expect("publish");
        fs::write(object_path(&store.metadata, &digest).unwrap(), b"tampered")
            .expect("tamper blob");
        assert!(store.active_state().expect("metadata state").is_some());
        assert_eq!(store.list().expect("metadata list").len(), 1);
        assert!(matches!(
            store.entry("000000000001"),
            Err(HistoryError::Corrupt(_))
        ));
        assert!(matches!(
            store.active_bundle(),
            Err(HistoryError::Corrupt(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn history_asset_blobs_must_be_owned_regular_files() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("Project root");
        let wav = directory.path().join("media/voice.wav");
        let bytes = write_test_wav(&wav, &[0, 100]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&bytes),
        )
        .expect("source");
        let loaded = load_project(directory.path()).expect("Candidate");
        let digest = hash_bytes(&bytes);
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &loaded,
                Publication::new(ChangeOrigin::system("test"), "Media", "bootstrap"),
            )
            .expect("publish");
        let blob = object_path(&store.metadata, &digest).unwrap();
        fs::remove_file(&blob).expect("remove owned blob");
        let outside = tempdir().expect("outside history");
        let external_blob = outside.path().join("blob");
        fs::write(&external_blob, bytes).expect("external blob");
        symlink(external_blob, blob).expect("blob symlink");

        assert!(matches!(
            store.active_bundle(),
            Err(HistoryError::Corrupt(_))
        ));
    }

    #[test]
    fn records_git_context_and_drafts_commit_messages() {
        let directory = tempdir().unwrap();
        let repo = directory.path();
        if git(repo, &["--version"]).is_none() {
            return;
        }
        let run = |args: &[&str]| git(repo, args).expect("temporary repository Git command");
        run(&["init", "-b", "main"]);
        run(&["config", "--local", "user.name", "Sam"]);
        run(&["config", "--local", "user.email", "sam@example.invalid"]);
        run(&["config", "--local", "commit.gpgsign", "false"]);
        run(&["config", "--local", "core.hooksPath", "/dev/null"]);
        let root = repo.join("song");
        fs::create_dir(&root).unwrap();
        let source = root.join(PROJECT_FILE);
        fs::write(&source, SOURCE).unwrap();
        run(&["add", "song"]);
        run(&["commit", "-m", "Start song"]);
        let head = run(&["rev-parse", "HEAD"]);
        let store = HistoryStore::open(&root).unwrap();
        let publish = |origin, summary, explanation| {
            store
                .publish(
                    &load_project(&root).unwrap(),
                    Publication::new(origin, summary, explanation),
                )
                .unwrap()
        };
        let first = publish(ChangeOrigin::human("tester"), "Initial state", "");
        assert_eq!(first.git_head.as_deref(), Some(head.as_str()));
        assert_eq!(first.git_branch.as_deref(), Some("main"));

        fs::write(repo.join("README"), "Outside Project").unwrap();
        run(&["add", "README"]);
        run(&["commit", "-m", "Unrelated commit"]);
        fs::write(&source, SOURCE.replace("-6db", "-3db")).unwrap();
        run(&["add", "song"]);
        run(&["commit", "-m", "Raise drums"]);
        run(&["checkout", "--detach"]);
        let incoming = publish(ChangeOrigin::human("tester"), "Incoming balance", "");
        assert_eq!(incoming.git_branch, None);
        for entry in [
            store.entry(&incoming.id).unwrap(),
            store.list().unwrap().pop().unwrap(),
        ] {
            let transition = entry.git_transition.unwrap();
            assert_eq!(transition.from, head);
            assert_eq!(Some(transition.to), incoming.git_head);
            assert_eq!(transition.commits.len(), 1);
            assert_eq!(transition.commits[0].author, "Sam");
            assert_eq!(transition.commits[0].subject, "Raise drums");
        }
        fs::write(&source, SOURCE.replace("-6db", "-2db")).unwrap();
        publish(
            ChangeOrigin::agent("Mixer"),
            "Lift drums",
            "Bring the kick forward",
        );
        assert_eq!(
            store.commit_message().unwrap().as_deref(),
            Some("Lift drums\n\n- (agent Mixer) Lift drums: Bring the kick forward")
        );
    }

    #[test]
    fn publishes_lists_diffs_and_restores_exact_source() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("project.crump"), SOURCE).unwrap();
        let first = load_project(directory.path()).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        let first_entry = store
            .publish(
                &first,
                Publication::new(
                    ChangeOrigin::system("test"),
                    "Initial state",
                    "Test bootstrap",
                ),
            )
            .unwrap();
        fs::write(
            directory.path().join("project.crump"),
            SOURCE.replace("-6db", "-3db"),
        )
        .unwrap();
        let second = load_project(directory.path()).unwrap();
        let second_entry = store
            .publish(
                &second,
                Publication::new(
                    ChangeOrigin::human("tester"),
                    "Raise drums",
                    "Audible balance change",
                ),
            )
            .unwrap();
        assert_eq!(first_entry.git_head, None);
        assert_eq!(first_entry.git_branch, None);
        assert!(store.diff(&second_entry.id).unwrap().contains("-3db"));
        let restored = store
            .restore(
                &first_entry.id,
                ChangeOrigin::human("tester"),
                "Undo level experiment",
            )
            .unwrap();
        assert_eq!(
            restored.restored_from.as_deref(),
            Some(first_entry.id.as_str())
        );
        assert_eq!(
            fs::read_to_string(directory.path().join("project.crump")).unwrap(),
            SOURCE
        );
        assert_eq!(store.list().unwrap().len(), 3);
    }

    #[test]
    fn rejects_a_candidate_that_changed_after_loading() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("project.crump");
        fs::write(&path, SOURCE).unwrap();
        let stale = load_project(directory.path()).unwrap();
        fs::write(&path, SOURCE.replace("0.5 0.5", "0.5 0.75")).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        let error = store
            .publish(
                &stale,
                Publication::new(ChangeOrigin::human("test"), "stale", "stale"),
            )
            .unwrap_err();
        assert!(matches!(error, HistoryError::StaleCandidate { .. }));
    }

    #[test]
    fn complete_source_transaction_rolls_back_a_failed_writer() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(PROJECT_FILE);
        fs::write(&path, SOURCE).unwrap();
        let before = load_project(directory.path()).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        store
            .publish(
                &before,
                Publication::new(ChangeOrigin::system("test"), "initial", "initial"),
            )
            .unwrap();

        let changed = SOURCE.replace("0.5 0.5", "0.5 0.75");
        let mut sources = before.sources.clone();
        sources.insert(PathBuf::from(PROJECT_FILE), changed.clone());
        let after = load_project_sources(before.root.clone(), sources);
        let result = store.commit_source_transaction(
            &before,
            &after,
            Publication::new(ChangeOrigin::human("test"), "change", "change"),
            || -> Result<(), HistoryError> {
                write_atomic(&path, changed.as_bytes())?;
                Err(HistoryError::Corrupt("injected writer failure".to_owned()))
            },
        );

        assert!(
            matches!(result, Err(HistoryError::Corrupt(message)) if message == "injected writer failure")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), SOURCE);
        assert_eq!(
            store.active_state().unwrap().unwrap().active_revision,
            before.revision
        );
        assert!(store.pending_source_transaction().unwrap().is_none());
    }

    #[test]
    fn startup_rolls_back_uncommitted_source_and_asset_bytes() {
        let directory = tempdir().expect("Project root");
        fs::write(directory.path().join(PROJECT_FILE), SOURCE).expect("Project source");
        let external = tempdir().expect("external media");
        let bytes = write_test_wav(&external.path().join("voice.wav"), &[0, 100, -100]);
        let before = load_project(directory.path()).expect("before Candidate");
        let after = bundle_with_asset(&before, &bytes);
        assert!(!after.diagnostics.has_errors());
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &before,
                Publication::new(ChangeOrigin::system("test"), "Initial", "bootstrap"),
            )
            .expect("publish before");
        store
            .begin_source_transaction(&before, &after)
            .expect("begin transaction");
        write_atomic(
            &directory.path().join(PROJECT_FILE),
            after
                .sources
                .get(Path::new(PROJECT_FILE))
                .expect("after source")
                .as_bytes(),
        )
        .expect("write source");
        write_atomic(&directory.path().join("media/voice.wav"), &bytes).expect("write asset");
        drop(store);

        let _recovered = HistoryStore::open(directory.path()).expect("recover rollback");
        assert_eq!(
            fs::read_to_string(directory.path().join(PROJECT_FILE)).expect("source"),
            SOURCE
        );
        assert!(!directory.path().join("media/voice.wav").exists());
    }

    #[test]
    fn startup_can_roll_back_to_an_invalid_candidate_source() {
        let directory = tempdir().expect("Project root");
        let source_path = directory.path().join(PROJECT_FILE);
        fs::write(&source_path, SOURCE).expect("Project source");
        let valid = load_project(directory.path()).expect("valid Candidate");
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &valid,
                Publication::new(ChangeOrigin::system("test"), "Initial", "bootstrap"),
            )
            .expect("publish");

        let invalid_source = "crump 1\nproject \"unfinished";
        fs::write(&source_path, invalid_source).expect("invalid Candidate source");
        let invalid = load_project(directory.path()).expect("invalid Candidate bundle");
        assert!(invalid.diagnostics.has_errors());
        store
            .begin_source_transaction(&invalid, &valid)
            .expect("journal repair transaction");
        drop(store);

        let _recovered = HistoryStore::open(directory.path()).expect("recover invalid Candidate");
        assert_eq!(
            fs::read_to_string(&source_path).expect("Candidate source"),
            invalid_source
        );
    }

    #[test]
    fn startup_rollback_preserves_invalid_media_bytes_touched_by_restore() {
        let directory = tempdir().expect("Project root");
        let wav = directory.path().join("media/voice.wav");
        let valid_bytes = write_test_wav(&wav, &[0, 100]);
        fs::write(
            directory.path().join(PROJECT_FILE),
            source_with_asset(&valid_bytes),
        )
        .expect("Project source");
        let valid = load_project(directory.path()).expect("valid Candidate");
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &valid,
                Publication::new(ChangeOrigin::system("test"), "Initial", "bootstrap"),
            )
            .expect("publish");
        let active = store
            .active_bundle()
            .expect("Active bundle")
            .expect("Active state");

        let invalid_bytes = b"not a WAV, but still user-owned bytes";
        fs::write(&wav, invalid_bytes).expect("invalid Candidate media");
        let invalid = load_project(directory.path()).expect("invalid Candidate bundle");
        assert!(invalid.diagnostics.has_errors());
        store
            .begin_source_transaction(&invalid, &active)
            .expect("journal restore transaction");
        write_atomic(&wav, &valid_bytes).expect("partial restore write");
        drop(store);

        let _recovered = HistoryStore::open(directory.path()).expect("recover invalid media");
        assert_eq!(fs::read(&wav).expect("Candidate media"), invalid_bytes);
    }

    #[test]
    fn startup_completes_committed_source_and_asset_bytes() {
        let directory = tempdir().expect("Project root");
        fs::write(directory.path().join(PROJECT_FILE), SOURCE).expect("Project source");
        let external = tempdir().expect("external media");
        let bytes = write_test_wav(&external.path().join("voice.wav"), &[0, 100, -100]);
        let before = load_project(directory.path()).expect("before Candidate");
        let after = bundle_with_asset(&before, &bytes);
        let store = HistoryStore::open(directory.path()).expect("History");
        store
            .publish(
                &before,
                Publication::new(ChangeOrigin::system("test"), "Initial", "bootstrap"),
            )
            .expect("publish before");
        store
            .begin_source_transaction(&before, &after)
            .expect("begin transaction");
        write_atomic(
            &directory.path().join(PROJECT_FILE),
            after
                .sources
                .get(Path::new(PROJECT_FILE))
                .expect("after source")
                .as_bytes(),
        )
        .expect("write source");
        write_atomic(&directory.path().join("media/voice.wav"), &bytes).expect("write asset");
        store
            .publish(
                &after,
                Publication::new(ChangeOrigin::human("test"), "Import", "commit media"),
            )
            .expect("publish after");
        drop(store);

        let recovered = HistoryStore::open(directory.path()).expect("recover commit");
        assert_eq!(
            fs::read(directory.path().join("media/voice.wav")).expect("asset"),
            bytes
        );
        assert_eq!(
            recovered
                .active_bundle()
                .expect("Active bundle")
                .expect("Active state")
                .revision,
            after.revision
        );
    }

    #[test]
    fn startup_rolls_back_an_uncommitted_source_transaction() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("project.crump");
        fs::write(&path, SOURCE).unwrap();
        let before = load_project(directory.path()).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        store
            .publish(
                &before,
                Publication::new(ChangeOrigin::system("test"), "initial", "initial"),
            )
            .unwrap();
        drop(store);

        let changed = SOURCE.replace("0.5 0.5", "0.5 0.75");
        let mut sources = before.sources.clone();
        sources.insert(PathBuf::from("project.crump"), changed.clone());
        let after = load_project_sources(before.root.clone(), sources);
        let store = HistoryStore::open(directory.path()).unwrap();
        store.begin_source_transaction(&before, &after).unwrap();
        write_atomic(&path, changed.as_bytes()).unwrap();
        drop(store);

        let recovered = HistoryStore::open(directory.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), SOURCE);
        assert!(recovered.pending_source_transaction().unwrap().is_none());
    }

    #[test]
    fn restores_materialized_personal_library_modules_exactly() {
        const MODULE: &str = r#"crump-module 1
instrument shared "Shared" stock_drums {
  polyphony 4
  parameter tone "Tone" ratio 0 1 0.4 0.4
  faceplate {
    control tone "Tone" "Brightness" maps tone
  }
}
"#;
        let directory = tempdir().unwrap();
        let root_source = SOURCE.replacen("crump 1\n", "crump 1\nimport \"library:shared\"\n", 1);
        let module_path = directory.path().join("library/shared.crump");
        fs::create_dir_all(module_path.parent().unwrap()).unwrap();
        fs::write(directory.path().join(PROJECT_FILE), &root_source).unwrap();
        fs::write(&module_path, MODULE).unwrap();

        let first = load_project(directory.path()).unwrap();
        assert!(!first.diagnostics.has_errors());
        let store = HistoryStore::open(directory.path()).unwrap();
        let first_entry = store
            .publish(
                &first,
                Publication::new(ChangeOrigin::system("test"), "initial", "initial"),
            )
            .unwrap();
        fs::write(&module_path, MODULE.replace("0.4 0.4", "0.4 0.7")).unwrap();
        let second = load_project(directory.path()).unwrap();
        store
            .publish(
                &second,
                Publication::new(ChangeOrigin::human("test"), "change", "change"),
            )
            .unwrap();

        store
            .restore(
                &first_entry.id,
                ChangeOrigin::human("test"),
                "restore library module",
            )
            .unwrap();
        assert_eq!(fs::read_to_string(module_path).unwrap(), MODULE);
        let mut paths = fs::read_dir(store.metadata.join("objects"))
            .unwrap()
            .flat_map(|directory| fs::read_dir(directory.unwrap().path()).unwrap())
            .map(|file| file.unwrap().path())
            .collect::<Vec<_>>();
        paths.sort();
        let mut expected = [
            root_source,
            MODULE.to_owned(),
            MODULE.replace("0.4 0.4", "0.4 0.7"),
        ]
        .map(|text| object_path(&store.metadata, &hash_bytes(text.as_bytes())).unwrap());
        expected.sort();
        assert_eq!(paths, expected);
    }

    #[test]
    fn immutable_source_objects_and_rolled_back_publication() {
        let directory = tempdir().unwrap();
        let root = directory.path();
        let source = root.join(PROJECT_FILE);
        fs::write(&source, SOURCE).unwrap();
        let store = HistoryStore::open(root).unwrap();
        let initial = load_project(root).unwrap();
        let publish = |bundle: &ProjectBundle| {
            store.publish(
                bundle,
                Publication::new(ChangeOrigin::system("test"), "publish", "test"),
            )
        };
        let first = publish(&initial).unwrap();
        let blob = object_path(&store.metadata, &hash_bytes(SOURCE.as_bytes())).unwrap();
        assert_eq!(fs::read(&blob).unwrap(), SOURCE.as_bytes());
        for _ in 0..3 {
            store
                .restore(&first.id, ChangeOrigin::human("test"), "repeat")
                .unwrap();
        }
        let count: u32 = store
            .db
            .query_row("SELECT count(*) FROM tree_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let previous = store.active_state().unwrap().unwrap();
        fs::write(&source, format!("{SOURCE}\n")).unwrap();
        let candidate = load_project(root).unwrap();
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER fail_publication BEFORE UPDATE ON active
             BEGIN SELECT RAISE(ABORT, 'test interruption'); END;",
            )
            .unwrap();
        assert!(publish(&candidate).is_err());
        let orphan = object_path(
            &store.metadata,
            &hash_bytes(candidate.sources[Path::new(PROJECT_FILE)].as_bytes()),
        )
        .unwrap();
        assert!(orphan.is_file());
        drop(store);
        let store = HistoryStore::open(root).unwrap();
        assert_eq!(
            store.active_state().unwrap().unwrap().active_entry,
            previous.active_entry
        );
        assert_eq!(store.list().unwrap().len(), 4);
        assert_eq!(store.gc().unwrap(), 1);
        assert!(!orphan.exists());

        fs::write(&blob, b"corrupt").unwrap();
        assert!(store.active_bundle().is_err());
        fs::remove_file(blob).unwrap();
        assert!(store.active_bundle().is_err());
    }

    #[test]
    fn an_override_cannot_adopt_another_projects_default_store() {
        let owner = tempdir().unwrap();
        fs::write(owner.path().join(PROJECT_FILE), SOURCE).unwrap();
        let owner_root = owner.path().canonicalize().unwrap();
        let store = HistoryStore::open(&owner_root).unwrap();
        store
            .publish(
                &load_project(&owner_root).unwrap(),
                Publication::new(ChangeOrigin::human("test"), "baseline", ""),
            )
            .unwrap();
        drop(store);

        let intruder = tempdir().unwrap();
        let intruder_root = intruder.path().canonicalize().unwrap();
        let error = HistoryStore::open_at(intruder_root, owner_root.join(METADATA_DIR))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("belongs to Project"), "{error}");
        // The owner still opens its own store normally.
        assert_eq!(
            HistoryStore::open(&owner_root)
                .unwrap()
                .list()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn metadata_override_and_legacy_rejection() {
        let project = tempdir().unwrap();
        let override_dir = tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let store = HistoryStore::open_at(root.clone(), override_dir.path().to_owned()).unwrap();
        assert_eq!(
            fs::read(override_dir.path().join(".gitignore")).unwrap(),
            b"*\n"
        );
        assert!(override_dir.path().join("history.db").is_file());
        assert!(!root.join(METADATA_DIR).exists());
        drop(store);
        HistoryStore::open_at(root.clone(), override_dir.path().to_owned()).unwrap();
        let other = tempdir().unwrap();
        let other_root = other.path().canonicalize().unwrap();
        let error = HistoryStore::open_at(other_root, override_dir.path().to_owned())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("belongs to Project"), "{error}");
        fs::create_dir_all(root.join(".crump/history/snapshots")).unwrap();
        let error = HistoryStore::open_at(root.clone(), root.join(METADATA_DIR))
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("Delete") && error.contains(".crump"),
            "{error}"
        );
    }

    #[test]
    fn rejects_noncanonical_entry_ids_before_path_resolution() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join(PROJECT_FILE), SOURCE).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        let error = store.entry("../../outside").unwrap_err();
        assert!(matches!(error, HistoryError::UnknownEntry(_)));
    }

    #[test]
    fn startup_completes_a_committed_source_transaction() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("project.crump");
        fs::write(&path, SOURCE).unwrap();
        let before = load_project(directory.path()).unwrap();
        let store = HistoryStore::open(directory.path()).unwrap();
        store
            .publish(
                &before,
                Publication::new(ChangeOrigin::system("test"), "initial", "initial"),
            )
            .unwrap();

        let changed = SOURCE.replace("0.5 0.5", "0.5 0.75");
        let mut sources = before.sources.clone();
        sources.insert(PathBuf::from("project.crump"), changed.clone());
        let after = load_project_sources(before.root.clone(), sources);
        store.begin_source_transaction(&before, &after).unwrap();
        write_atomic(&path, changed.as_bytes()).unwrap();
        store
            .publish(
                &after,
                Publication::new(ChangeOrigin::human("test"), "change", "change"),
            )
            .unwrap();
        drop(store);

        let recovered = HistoryStore::open(directory.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
        assert_eq!(recovered.list().unwrap().len(), 2);
        assert!(recovered.pending_source_transaction().unwrap().is_none());
    }
}
