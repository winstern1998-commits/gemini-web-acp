use crate::lock::FileLock;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedTab {
    pub target_id: String,
    pub session_id: String,
    pub url: String,
    pub last_used_ms: u64,
    #[serde(default)]
    pub busy: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ManagedTabsFile {
    #[serde(default)]
    tabs: Vec<ManagedTab>,
}

/// Pure LRU eviction planner.
/// Given the managed tabs list, the set of currently alive browser page target IDs,
/// and `max_open_tabs`, returns the ordered list of **idle, managed** target IDs
/// that should be closed so opening 1 new tab stays within `max_open_tabs`.
///
/// Guarantees:
/// - Never evicts any tab with `busy == true`.
/// - Never touches unmanaged user tabs (only target IDs present in `managed`).
pub fn select_tabs_to_evict(
    managed: &[ManagedTab],
    live_target_ids: &HashSet<String>,
    max_open_tabs: usize,
) -> Vec<String> {
    let cap = max_open_tabs.max(1);
    let mut live_managed: Vec<&ManagedTab> = managed
        .iter()
        .filter(|t| live_target_ids.contains(&t.target_id))
        .collect();

    if live_managed.len() < cap {
        return Vec::new();
    }

    // Need enough room so (live_managed.len() - evicted + 1) <= cap
    let to_evict_count = (live_managed.len() + 1).saturating_sub(cap);

    // Sort candidates oldest-first (LRU)
    live_managed.sort_by_key(|t| t.last_used_ms);

    live_managed
        .into_iter()
        .filter(|t| !t.busy)
        .take(to_evict_count)
        .map(|t| t.target_id.clone())
        .collect()
}

#[derive(Debug, Clone)]
pub struct ManagedTabStore {
    data_dir: PathBuf,
}

impl ManagedTabStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }

    fn json_path(&self) -> PathBuf {
        self.data_dir.join("managed-tabs.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.data_dir.join("managed-tabs.lock")
    }

    pub fn list(&self) -> Vec<ManagedTab> {
        self.read_unlocked().tabs
    }

    pub fn find_live_tab_for_session(
        &self,
        session_id: &str,
        live_target_ids: &HashSet<String>,
    ) -> Option<ManagedTab> {
        let state = self.read_unlocked();
        state
            .tabs
            .into_iter()
            .filter(|t| t.session_id == session_id && live_target_ids.contains(&t.target_id))
            .max_by_key(|t| t.last_used_ms)
    }

    pub fn plan_evictions(
        &self,
        live_target_ids: &HashSet<String>,
        max_open_tabs: usize,
    ) -> Result<Vec<String>, String> {
        let _lock = FileLock::acquire(
            self.lock_path(),
            Duration::from_secs(5),
            Duration::from_secs(30),
        )?;
        let mut state = self.read_unlocked();
        state.tabs.retain(|t| live_target_ids.contains(&t.target_id));
        let evict = select_tabs_to_evict(&state.tabs, live_target_ids, max_open_tabs);
        self.write_unlocked(&state)?;
        Ok(evict)
    }

    pub fn upsert(
        &self,
        target_id: &str,
        session_id: &str,
        url: &str,
        busy: bool,
        live_target_ids: Option<&HashSet<String>>,
    ) -> Result<(), String> {
        let _lock = FileLock::acquire(
            self.lock_path(),
            Duration::from_secs(5),
            Duration::from_secs(30),
        )?;
        let mut state = self.read_unlocked();
        if let Some(live) = live_target_ids {
            state
                .tabs
                .retain(|t| live.contains(&t.target_id) || t.target_id == target_id);
        }
        let now = now_millis();
        if let Some(existing) = state.tabs.iter_mut().find(|t| t.target_id == target_id) {
            existing.session_id = session_id.to_string();
            existing.url = url.to_string();
            existing.last_used_ms = now;
            existing.busy = busy;
        } else {
            state.tabs.push(ManagedTab {
                target_id: target_id.to_string(),
                session_id: session_id.to_string(),
                url: url.to_string(),
                last_used_ms: now,
                busy,
            });
        }
        self.write_unlocked(&state)
    }

    pub fn set_busy(&self, target_id: &str, busy: bool, url: Option<&str>) -> Result<(), String> {
        let _lock = FileLock::acquire(
            self.lock_path(),
            Duration::from_secs(5),
            Duration::from_secs(30),
        )?;
        let mut state = self.read_unlocked();
        if let Some(existing) = state.tabs.iter_mut().find(|t| t.target_id == target_id) {
            existing.busy = busy;
            existing.last_used_ms = now_millis();
            if let Some(u) = url {
                existing.url = u.to_string();
            }
            self.write_unlocked(&state)?;
        }
        Ok(())
    }

    pub fn remove_targets(&self, target_ids: &[String]) -> Result<(), String> {
        if target_ids.is_empty() {
            return Ok(());
        }
        let _lock = FileLock::acquire(
            self.lock_path(),
            Duration::from_secs(5),
            Duration::from_secs(30),
        )?;
        let mut state = self.read_unlocked();
        let drop_set: HashSet<&str> = target_ids.iter().map(String::as_str).collect();
        state.tabs.retain(|t| !drop_set.contains(t.target_id.as_str()));
        self.write_unlocked(&state)
    }

    fn read_unlocked(&self) -> ManagedTabsFile {
        let Ok(raw) = std::fs::read_to_string(self.json_path()) else {
            return ManagedTabsFile::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn write_unlocked(&self, state: &ManagedTabsFile) -> Result<(), String> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| {
            format!(
                "Failed to create data dir '{}': {}",
                self.data_dir.display(),
                e
            )
        })?;
        let path = self.json_path();
        let tmp = self
            .data_dir
            .join(format!("managed-tabs.{}.tmp", Uuid::new_v4()));
        let json = serde_json::to_string_pretty(state)
            .map_err(|e| format!("Failed to serialize managed-tabs.json: {}", e))?;
        std::fs::write(&tmp, json).map_err(|e| {
            format!(
                "Failed to write temp managed tabs '{}': {}",
                tmp.display(),
                e
            )
        })?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            std::fs::rename(&tmp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!(
                    "Failed to commit managed-tabs.json '{}': {}",
                    path.display(),
                    e
                )
            })?;
        }
        Ok(())
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
