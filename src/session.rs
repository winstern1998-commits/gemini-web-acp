use crate::config::ModelChoice;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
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
    pub conversation_url: Option<String>,
    #[serde(default)]
    pub history: Vec<TurnRecord>,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

#[derive(Debug, Clone)]
pub struct SessionStore {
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
        Ok(Self { sessions_dir })
    }

    pub fn create(&self, cwd: String, model: ModelChoice) -> Result<SessionRecord, String> {
        let now = now_secs();
        let record = SessionRecord {
            session_id: Uuid::new_v4().to_string(),
            cwd,
            model,
            conversation_url: None,
            history: Vec::new(),
            created_at_secs: now,
            updated_at_secs: now,
        };
        self.save(&record)?;
        Ok(record)
    }

    pub fn load(&self, session_id: &str) -> Result<Option<SessionRecord>, String> {
        let path = self.session_path(session_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "Failed to read session file '{}': {}",
                path.display(),
                e
            )
        })?;
        let record: SessionRecord = serde_json::from_str(&raw).map_err(|e| {
            format!(
                "Failed to parse session file '{}': {}",
                path.display(),
                e
            )
        })?;
        Ok(Some(record))
    }

    pub fn save(&self, record: &SessionRecord) -> Result<(), String> {
        let path = self.session_path(&record.session_id)?;
        let tmp_path = self
            .sessions_dir
            .join(format!("{}.{}.tmp", record.session_id, Uuid::new_v4()));
        let json = serde_json::to_string_pretty(record)
            .map_err(|e| format!("Failed to serialize session: {}", e))?;
        std::fs::write(&tmp_path, json).map_err(|e| {
            format!(
                "Failed to write temp session file '{}': {}",
                tmp_path.display(),
                e
            )
        })?;
        if let Err(e) = std::fs::rename(&tmp_path, &path) {
            // On Windows rename over existing file can fail in some cases; fallback to remove + rename
            let _ = std::fs::remove_file(&path);
            std::fs::rename(&tmp_path, &path).map_err(|e2| {
                let _ = std::fs::remove_file(&tmp_path);
                format!(
                    "Failed to commit session file '{}': {} / {}",
                    path.display(),
                    e,
                    e2
                )
            })?;
        }
        Ok(())
    }

    fn session_path(&self, session_id: &str) -> Result<PathBuf, String> {
        if session_id.is_empty()
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("Invalid sessionId '{}'", session_id));
        }
        Ok(self.sessions_dir.join(format!("{}.json", session_id)))
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
