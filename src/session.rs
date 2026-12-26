use crate::config::{ModelChoice, SessionMode};
use crate::lock::{atomic_replace_file, FileLock};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnRecord {
    pub user: String,
    #[serde(default)]
    pub thoughts: Vec<String>,
    pub assistant: String,
    pub timestamp_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionRecord {
    pub session_id: String,
    pub cwd: String,
    pub model: ModelChoice,
    #[serde(default)]
    pub session_mode: SessionMode,
    pub conversation_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orca_session_id: Option<String>,
    #[serde(default)]
    pub orca_confirmed_present: bool,
    #[serde(default)]
    pub context_injected: bool,
    #[serde(default)]
    pub context_deferred: bool,
    #[serde(default)]
    pub history: Vec<TurnRecord>,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionsIndex {
    #[serde(default)]
    sessions: BTreeMap<String, SessionRecord>,
}

/// Cross-process concurrent-safe persistent session store.
/// Uses a cross-process file lock + load-merge-atomic-rename on `<data_dir>/sessions.json`,
/// with automatic read fallback for legacy `<data_dir>/sessions/<session_id>.json` files.
#[derive(Debug, Clone)]
pub struct SessionStore {
    data_dir: PathBuf,
    sessions_dir: PathBuf,
}

impl SessionStore {
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        let sessions_dir = data_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).map_err(|e| {
            format!(
                "Failed to create sessions directory '{}': {}",
                sessions_dir.display(),
                e
            )
        })?;
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            sessions_dir,
        })
    }

    fn index_path(&self) -> PathBuf {
        self.data_dir.join("sessions.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.data_dir.join("sessions.lock")
    }

    pub fn create(&self, cwd: String, model: ModelChoice) -> Result<SessionRecord, String> {
        self.create_with_mode(cwd, model, SessionMode::default())
    }

    pub fn create_with_mode(
        &self,
        cwd: String,
        model: ModelChoice,
        session_mode: SessionMode,
    ) -> Result<SessionRecord, String> {
        self.create_with_mode_and_orca_id(cwd, model, session_mode, None)
    }

    pub fn create_with_mode_and_orca_id(
        &self,
        cwd: String,
        model: ModelChoice,
        session_mode: SessionMode,
        orca_session_id: Option<String>,
    ) -> Result<SessionRecord, String> {
        let now = now_secs();
        let clean_orca_id = orca_session_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let record = SessionRecord {
            session_id: Uuid::new_v4().to_string(),
            cwd,
            model,
            session_mode,
            conversation_url: None,
            orca_session_id: clean_orca_id,
            orca_confirmed_present: false,
            context_injected: false,
            context_deferred: false,
            history: Vec::new(),
            created_at_secs: now,
            updated_at_secs: now,
        };
        self.save(&record)?;
        Ok(record)
    }

    pub fn load(&self, session_id: &str) -> Result<Option<SessionRecord>, String> {
        validate_session_id(session_id)?;
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let index = self.read_index_unlocked()?;
        if let Some(rec) = index.sessions.get(session_id) {
            return Ok(Some(rec.clone()));
        }
        // Backward-compatible fallback to legacy per-session JSON file
        let legacy_path = self.sessions_dir.join(format!("{}.json", session_id));
        if legacy_path.exists() {
            let raw = std::fs::read_to_string(&legacy_path).map_err(|e| {
                format!(
                    "Failed to read legacy session file '{}': {}",
                    legacy_path.display(),
                    e
                )
            })?;
            let rec: SessionRecord = serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Failed to parse legacy session file '{}': {}",
                    legacy_path.display(),
                    e
                )
            })?;
            return Ok(Some(rec));
        }
        Ok(None)
    }

    pub fn list_all(&self) -> Result<Vec<SessionRecord>, String> {
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let index = self.read_index_unlocked()?;
        Ok(index.sessions.into_values().collect())
    }

    /// Merge-on-save into `<data_dir>/sessions.json` under cross-process lock + atomic rename.
    /// Concurrent processes updating different session IDs never clobber each other.
    pub fn save(&self, record: &SessionRecord) -> Result<(), String> {
        validate_session_id(&record.session_id)?;
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut index = self.read_index_unlocked()?;
        let merged = match index.sessions.get(&record.session_id) {
            Some(existing) => merge_session_record(existing, record),
            None => record.clone(),
        };
        index.sessions.insert(record.session_id.clone(), merged);
        self.write_index_unlocked(&index)
    }

    /// Atomically load, mutate, and merge-save a session under a single cross-process lock.
    pub fn update<F>(&self, session_id: &str, mutator: F) -> Result<Option<SessionRecord>, String>
    where
        F: FnOnce(&mut SessionRecord),
    {
        validate_session_id(session_id)?;
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut index = self.read_index_unlocked()?;
        if !index.sessions.contains_key(session_id) {
            let legacy_path = self.sessions_dir.join(format!("{}.json", session_id));
            if legacy_path.exists() {
                if let Ok(raw) = std::fs::read_to_string(&legacy_path) {
                    if let Ok(rec) = serde_json::from_str::<SessionRecord>(&raw) {
                        index.sessions.insert(session_id.to_string(), rec);
                    }
                }
            }
        }
        let Some(rec) = index.sessions.get_mut(session_id) else {
            return Ok(None);
        };
        mutator(rec);
        rec.updated_at_secs = now_secs();
        let updated = rec.clone();
        self.write_index_unlocked(&index)?;
        Ok(Some(updated))
    }

    /// Atomically mark `orca_confirmed_present = true` for `session_id` without advancing
    /// `updated_at_secs`, returning `Ok(true)` if the flag transitioned from `false` to `true`.
    pub fn mark_orca_confirmed_present(&self, session_id: &str) -> Result<bool, String> {
        validate_session_id(session_id)?;
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut index = self.read_index_unlocked()?;
        if !index.sessions.contains_key(session_id) {
            let legacy_path = self.sessions_dir.join(format!("{}.json", session_id));
            if legacy_path.exists() {
                if let Ok(raw) = std::fs::read_to_string(&legacy_path) {
                    if let Ok(rec) = serde_json::from_str::<SessionRecord>(&raw) {
                        index.sessions.insert(session_id.to_string(), rec);
                    }
                }
            }
        }
        let Some(rec) = index.sessions.get_mut(session_id) else {
            return Ok(false);
        };
        if rec.orca_confirmed_present {
            return Ok(false);
        }
        rec.orca_confirmed_present = true;
        self.write_index_unlocked(&index)?;
        Ok(true)
    }

    /// Atomically remove a session from `<data_dir>/sessions.json` (and any legacy per-session file).
    pub fn delete(&self, session_id: &str) -> Result<Option<SessionRecord>, String> {
        validate_session_id(session_id)?;
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut index = self.read_index_unlocked()?;
        let removed = index.sessions.remove(session_id);
        if removed.is_some() {
            self.write_index_unlocked(&index)?;
        }
        let legacy_path = self.sessions_dir.join(format!("{}.json", session_id));
        if legacy_path.exists() {
            let _ = std::fs::remove_file(&legacy_path);
        }
        Ok(removed)
    }

    fn read_index_unlocked(&self) -> Result<SessionsIndex, String> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(SessionsIndex::default());
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!("Failed to read sessions index '{}': {}", path.display(), e)
        })?;
        if raw.trim().is_empty() {
            return Ok(SessionsIndex::default());
        }
        serde_json::from_str(&raw).map_err(|e| {
            format!("Failed to parse sessions index '{}': {}", path.display(), e)
        })
    }

    fn write_index_unlocked(&self, index: &SessionsIndex) -> Result<(), String> {
        let path = self.index_path();
        let tmp_path = self
            .data_dir
            .join(format!("sessions.{}.tmp", Uuid::new_v4()));
        let json = serde_json::to_string_pretty(index)
            .map_err(|e| format!("Failed to serialize sessions.json: {}", e))?;
        std::fs::write(&tmp_path, json).map_err(|e| {
            format!(
                "Failed to write temp sessions file '{}': {}",
                tmp_path.display(),
                e
            )
        })?;
        atomic_replace_file(&tmp_path, &path)
    }
}

fn merge_session_record(existing: &SessionRecord, incoming: &SessionRecord) -> SessionRecord {
    let mut out = incoming.clone();
    // Preserve conversation_url if incoming hasn't observed it yet
    if out.conversation_url.is_none() && existing.conversation_url.is_some() {
        out.conversation_url = existing.conversation_url.clone();
    }
    // Preserve orca_session_id if incoming hasn't set it
    if out.orca_session_id.is_none() && existing.orca_session_id.is_some() {
        out.orca_session_id = existing.orca_session_id.clone();
    }
    out.orca_confirmed_present = existing.orca_confirmed_present || incoming.orca_confirmed_present;
    // Preserve longer history if a stale writer saved an older snapshot
    if out.history.len() < existing.history.len() {
        out.history = existing.history.clone();
    }
    out.context_injected = existing.context_injected || incoming.context_injected;
    out.context_deferred =
        !out.context_injected && (existing.context_deferred || incoming.context_deferred);
    out.created_at_secs = existing.created_at_secs.min(incoming.created_at_secs);
    out.updated_at_secs = existing.updated_at_secs.max(incoming.updated_at_secs);
    out
}

fn validate_session_id(session_id: &str) -> Result<(), String> {
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("Invalid sessionId '{}'", session_id));
    }
    Ok(())
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Strictly read-only loader for `<data_dir>/sessions.json`.
/// When `sessions.json` exists, it is authoritative for live sessions (preventing
/// deleted/ancient legacy `<data_dir>/sessions/*.json` files from hijacking lookups).
/// Legacy `sessions/*.json` files are only read as a fallback when `sessions.json`
/// does not exist yet. Never creates directories, lock files, or mutates `sessions.json`.
pub fn load_sessions_readonly(data_dir: &Path) -> Result<Vec<SessionRecord>, String> {
    let index_path = data_dir.join("sessions.json");
    if index_path.is_file() {
        let raw = std::fs::read_to_string(&index_path).map_err(|e| {
            format!(
                "Failed to read sessions index '{}': {}",
                index_path.display(),
                e
            )
        })?;
        let index = if raw.trim().is_empty() {
            SessionsIndex::default()
        } else {
            serde_json::from_str::<SessionsIndex>(&raw).map_err(|e| {
                format!(
                    "Failed to parse sessions index '{}': {}",
                    index_path.display(),
                    e
                )
            })?
        };
        return Ok(index.sessions.into_values().collect());
    }

    let mut index = SessionsIndex::default();
    let legacy_dir = data_dir.join("sessions");
    if legacy_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&legacy_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Ok(rec) = serde_json::from_str::<SessionRecord>(&raw) {
                        index.sessions.entry(rec.session_id.clone()).or_insert(rec);
                    }
                }
            }
        }
    }

    Ok(index.sessions.into_values().collect())
}
