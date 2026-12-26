use crate::cdp::CdpTarget;
use crate::gemini_web::{extract_gemini_chat_id, is_bare_gemini_app_url, is_conversation_url};
use crate::lock::{atomic_replace_file, FileLock};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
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
    select_tabs_to_evict_excluding(managed, live_target_ids, max_open_tabs, &HashSet::new(), true)
}

/// Pure LRU eviction planner with explicit protected targets and optional room-for-one-new-tab flag.
/// When `reserve_new_slot` is true, evicts enough idle managed tabs so
/// `(live_managed.len() - evicted + 1) <= cap`.
/// When `reserve_new_slot` is false (e.g. after registering an already-opened/adopted tab),
/// evicts enough idle managed tabs so `(live_managed.len() - evicted) <= cap`.
///
/// Guarantees:
/// - Never evicts any tab with `busy == true`.
/// - Never evicts any tab in `protected_target_ids`.
/// - Never evicts so many tabs that Chrome would be left with 0 page tabs.
pub fn select_tabs_to_evict_excluding(
    managed: &[ManagedTab],
    live_target_ids: &HashSet<String>,
    max_open_tabs: usize,
    protected_target_ids: &HashSet<String>,
    reserve_new_slot: bool,
) -> Vec<String> {
    let cap = max_open_tabs.max(1);
    let mut live_managed: Vec<&ManagedTab> = managed
        .iter()
        .filter(|t| live_target_ids.contains(&t.target_id))
        .collect();

    let projected = if reserve_new_slot {
        live_managed.len() + 1
    } else {
        live_managed.len()
    };
    if projected <= cap {
        return Vec::new();
    }

    let wanted = projected.saturating_sub(cap);
    // Never leave Chrome with 0 live page tabs (closing the last tab kills the browser process)
    let max_closable = live_target_ids.len().saturating_sub(1);
    let to_evict_count = wanted.min(max_closable);
    if to_evict_count == 0 {
        return Vec::new();
    }

    // Sort candidates oldest-first (LRU)
    live_managed.sort_by_key(|t| t.last_used_ms);

    live_managed
        .into_iter()
        .filter(|t| !t.busy && !protected_target_ids.contains(&t.target_id))
        .take(to_evict_count)
        .map(|t| t.target_id.clone())
        .collect()
}

/// Plan returned by [`select_reusable_tab_for_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabReusePlan {
    /// Existing live page target ID to connect to & reuse (or `None` to create a new tab).
    pub reuse_target_id: Option<String>,
    /// Whether the reused tab must be navigated to `target_url`.
    pub needs_navigate: bool,
    /// Extra idle duplicate page tabs for the same `chat_id` that can be safely closed.
    pub duplicate_chat_tabs_to_close: Vec<String>,
    /// Extra idle bare `/app` page tabs beyond keeping at most 1 idle bare `/app` tab.
    pub extra_bare_app_tabs_to_close: Vec<String>,
}

/// Find an idle (not `busy == true` in `managed`) bare `https://gemini.google.com/app` page tab.
pub fn find_idle_bare_app_tab<'a>(
    targets: &'a [CdpTarget],
    managed: &[ManagedTab],
) -> Option<&'a CdpTarget> {
    let busy_ids: HashSet<&str> = managed
        .iter()
        .filter(|t| t.busy)
        .map(|t| t.target_id.as_str())
        .collect();
    targets.iter().find(|t| {
        t.target_type == "page"
            && is_bare_gemini_app_url(&t.url)
            && !busy_ids.contains(t.id.as_str())
    })
}

/// Plan opportunistic cleanup of redundant idle bare `https://gemini.google.com/app` page tabs,
/// keeping at most `max_idle_bare_app` (normally `1`) idle bare `/app` tabs.
///
/// Guarantees:
/// - Never closes any busy tab (`managed.busy == true`).
/// - Never closes any tab in `protected_target_ids`.
/// - Never closes the last remaining live page tab in Chrome (even accounting for
///   `already_closing_count` tabs being closed in the same pass).
pub fn plan_extra_bare_app_tabs_to_close(
    targets: &[CdpTarget],
    managed: &[ManagedTab],
    protected_target_ids: &HashSet<String>,
    already_closing_count: usize,
    max_idle_bare_app: usize,
) -> Vec<String> {
    let page_targets: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .collect();
    let remaining_after_prior = page_targets.len().saturating_sub(already_closing_count);
    if remaining_after_prior <= 1 {
        return Vec::new();
    }

    let busy_ids: HashSet<&str> = managed
        .iter()
        .filter(|t| t.busy)
        .map(|t| t.target_id.as_str())
        .collect();

    let idle_bare: Vec<&CdpTarget> = page_targets
        .into_iter()
        .filter(|t| {
            is_bare_gemini_app_url(&t.url)
                && !busy_ids.contains(t.id.as_str())
                && !protected_target_ids.contains(&t.id)
        })
        .collect();

    if idle_bare.len() <= max_idle_bare_app {
        return Vec::new();
    }

    let max_closable = remaining_after_prior.saturating_sub(1);
    idle_bare
        .into_iter()
        .skip(max_idle_bare_app)
        .take(max_closable)
        .map(|t| t.id.clone())
        .collect()
}

/// Pure, deterministic tab-reuse planner for `ensure_session_tab`.
///
/// Resolution order:
/// 1. When `target_url` has a `chat_id` (`extract_gemini_chat_id`):
///    - Scan ALL live `page` targets for any tab whose URL matches that `chat_id` and is not
///      `busy: true` under a different session.
///    - Adopt & reuse the best matching tab (`needs_navigate = false`), and schedule any extra
///      idle duplicate tabs for that exact `chat_id` for closure.
/// 2. Otherwise check the session's own existing live tab (`in_memory_target_id` or
///    `ManagedTabStore` entry for `session_id`, not busy under another session).
///    - For bare `/app` target URLs, only reuse the session's existing tab if it is already
///      a bare `/app` tab (so a new chat never overwrites an existing conversation tab!).
/// 3. If still no match, look for an existing idle bare `https://gemini.google.com/app` tab
///    (not marked `busy: true` in `managed`) and adopt it (`needs_navigate = !is_bare_target`).
/// 4. Opportunistically schedule redundant idle bare `/app` tabs beyond 1 for closure,
///    strictly preserving busy tabs, the chosen reuse tab, and at least 1 live page tab in Chrome.
pub fn select_reusable_tab_for_session(
    targets: &[CdpTarget],
    managed: &[ManagedTab],
    session_id: &str,
    in_memory_target_id: Option<&str>,
    target_url: &str,
) -> TabReusePlan {
    let page_targets: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .collect();
    let total_pages = page_targets.len();

    let managed_by_id: HashMap<&str, &ManagedTab> = managed
        .iter()
        .map(|t| (t.target_id.as_str(), t))
        .collect();
    let busy_any: HashSet<&str> = managed
        .iter()
        .filter(|t| t.busy)
        .map(|t| t.target_id.as_str())
        .collect();
    let busy_other: HashSet<&str> = managed
        .iter()
        .filter(|t| t.busy && t.session_id != session_id)
        .map(|t| t.target_id.as_str())
        .collect();

    let target_chat_id = extract_gemini_chat_id(target_url);
    let target_is_bare_app = is_bare_gemini_app_url(target_url);

    let mut reuse_target_id: Option<String> = None;
    let mut needs_navigate = false;
    let mut duplicate_chat_tabs_to_close: Vec<String> = Vec::new();

    // 1. Strict chat_id deduplication across ALL live page targets
    if let Some(ref cid) = target_chat_id {
        let mut chat_matches: Vec<&CdpTarget> = page_targets
            .iter()
            .copied()
            .filter(|t| {
                extract_gemini_chat_id(&t.url).as_deref() == Some(cid.as_str())
                    && !busy_other.contains(t.id.as_str())
            })
            .collect();

        if !chat_matches.is_empty() {
            // Prefer in-memory tab -> managed tab for this session -> newest managed tab -> first live tab
            chat_matches.sort_by_key(|t| {
                let in_mem = if in_memory_target_id == Some(t.id.as_str()) {
                    1u8
                } else {
                    0u8
                };
                let same_sess = managed_by_id
                    .get(t.id.as_str())
                    .map(|m| if m.session_id == session_id { 1u8 } else { 0u8 })
                    .unwrap_or(0);
                let is_managed = if managed_by_id.contains_key(t.id.as_str()) {
                    1u8
                } else {
                    0u8
                };
                let last_used = managed_by_id
                    .get(t.id.as_str())
                    .map(|m| m.last_used_ms)
                    .unwrap_or(0);
                std::cmp::Reverse((in_mem, same_sess, is_managed, last_used))
            });

            let chosen = chat_matches[0];
            reuse_target_id = Some(chosen.id.clone());
            needs_navigate = false;

            // Close any extra idle duplicate tabs for this exact same chat_id
            // (never closing busy tabs or the last remaining page tab in Chrome)
            let max_dup_closable = total_pages.saturating_sub(1);
            for dup in chat_matches.into_iter().skip(1) {
                if duplicate_chat_tabs_to_close.len() >= max_dup_closable {
                    break;
                }
                if !busy_any.contains(dup.id.as_str()) {
                    duplicate_chat_tabs_to_close.push(dup.id.clone());
                }
            }
        }
    }

    // 2. Fallback to session's own live tab (in-memory first, then ManagedTabStore)
    if reuse_target_id.is_none() {
        let session_managed_id = managed
            .iter()
            .filter(|m| {
                m.session_id == session_id
                    && page_targets.iter().any(|p| p.id == m.target_id)
            })
            .max_by_key(|m| m.last_used_ms)
            .map(|m| m.target_id.as_str());

        let existing_id = in_memory_target_id
            .filter(|id| page_targets.iter().any(|p| p.id == *id))
            .or(session_managed_id);

        if let Some(eid) = existing_id {
            if !busy_other.contains(eid) {
                if let Some(target) = page_targets.iter().copied().find(|p| p.id == eid) {
                    if target_is_bare_app {
                        // Only reuse the session's existing tab for a bare /app new-chat request
                        // if that tab is itself a bare /app tab or non-Gemini blank tab.
                        if is_bare_gemini_app_url(&target.url) {
                            reuse_target_id = Some(target.id.clone());
                            needs_navigate = false;
                        } else if !is_conversation_url(&target.url) {
                            reuse_target_id = Some(target.id.clone());
                            needs_navigate = true;
                        }
                    } else {
                        let nav = (is_conversation_url(target_url)
                            && !target.url.starts_with(target_url))
                            || !target.url.contains("gemini.google.com");
                        reuse_target_id = Some(target.id.clone());
                        needs_navigate = nav;
                    }
                }
            }
        }
    }

    // 3. Reuse an existing idle bare https://gemini.google.com/app tab instead of spawning a new one
    if reuse_target_id.is_none() {
        if let Some(bare) = find_idle_bare_app_tab(targets, managed) {
            reuse_target_id = Some(bare.id.clone());
            needs_navigate = !target_is_bare_app;
        }
    }

    // 4. Opportunistic bare /app tab hygiene: keep at most 1 idle bare /app tab
    let mut protected: HashSet<String> = HashSet::new();
    if let Some(ref chosen) = reuse_target_id {
        protected.insert(chosen.clone());
    }
    for dup in &duplicate_chat_tabs_to_close {
        protected.insert(dup.clone());
    }
    let extra_bare_app_tabs_to_close = plan_extra_bare_app_tabs_to_close(
        targets,
        managed,
        &protected,
        duplicate_chat_tabs_to_close.len(),
        1,
    );

    TabReusePlan {
        reuse_target_id,
        needs_navigate,
        duplicate_chat_tabs_to_close,
        extra_bare_app_tabs_to_close,
    }
}

/// Pure plan produced by [`plan_idle_tab_sweep`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdleTabSweepPlan {
    /// True when closing all `tabs_to_close` would otherwise leave 0 live page tabs in Chrome.
    /// Callers MUST open and verify a bare `https://gemini.google.com/app` keep-alive tab BEFORE
    /// closing any expired tabs when this is true.
    pub need_keepalive_bare_tab: bool,
    /// Ordered list of expired idle conversation tabs and excess idle bare `/app` tabs to close.
    pub tabs_to_close: Vec<String>,
}

/// Pure, deterministic planner for automatic idle tab cleanup in dedicated Chrome.
///
/// Safety guarantees:
/// - `idle_ttl_secs == 0` disables cleanup completely (returns empty plan).
/// - Never schedules any tab with `busy == true` in `managed`.
/// - Managed conversation tabs (`/app/<chat_id>` or `/gem/<gem>/<chat_id>`) expire only when
///   `busy == false` and `now_ms - last_used_ms >= idle_ttl_secs * 1000`.
/// - Unmanaged conversation tabs are recorded in `unmanaged_first_seen_ms` on first observation
///   and expire only after remaining untouched for at least `idle_ttl_secs`.
/// - Keeps at most 1 idle bare `https://gemini.google.com/app` tab (schedules excess bare `/app`
///   tabs beyond 1 for closure).
/// - Leaves non-Gemini / auth / `/usage` tabs untouched.
/// - Sets `need_keepalive_bare_tab = true` whenever closing `tabs_to_close` would leave 0 live
///   page tabs in Chrome.
pub fn plan_idle_tab_sweep(
    targets: &[CdpTarget],
    managed: &[ManagedTab],
    unmanaged_first_seen_ms: &mut HashMap<String, u64>,
    now_ms: u64,
    idle_ttl_secs: u64,
) -> IdleTabSweepPlan {
    if idle_ttl_secs == 0 {
        return IdleTabSweepPlan::default();
    }

    let ttl_ms = idle_ttl_secs.saturating_mul(1000);
    let page_targets: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .collect();
    if page_targets.is_empty() {
        unmanaged_first_seen_ms.clear();
        return IdleTabSweepPlan::default();
    }

    let managed_by_id: HashMap<&str, &ManagedTab> = managed
        .iter()
        .map(|t| (t.target_id.as_str(), t))
        .collect();
    let live_page_ids: HashSet<&str> = page_targets.iter().map(|t| t.id.as_str()).collect();

    // Prune closed or now-managed entries from the in-memory unmanaged tracker.
    unmanaged_first_seen_ms.retain(|id, _| {
        live_page_ids.contains(id.as_str()) && !managed_by_id.contains_key(id.as_str())
    });

    let mut idle_bare_tabs: Vec<(usize, &CdpTarget, u64)> = Vec::new();
    let mut expired_conversation_tabs: Vec<(&CdpTarget, u64)> = Vec::new();

    for (idx, t) in page_targets.iter().copied().enumerate() {
        let managed_entry = managed_by_id.get(t.id.as_str()).copied();
        if managed_entry.map(|m| m.busy).unwrap_or(false) {
            continue;
        }

        if is_bare_gemini_app_url(&t.url) {
            let last_used = managed_entry.map(|m| m.last_used_ms).unwrap_or(0);
            idle_bare_tabs.push((idx, t, last_used));
            unmanaged_first_seen_ms.remove(&t.id);
        } else if is_conversation_url(&t.url) {
            if let Some(m) = managed_entry {
                if now_ms.saturating_sub(m.last_used_ms) >= ttl_ms {
                    expired_conversation_tabs.push((t, m.last_used_ms));
                }
            } else {
                let first_seen = *unmanaged_first_seen_ms
                    .entry(t.id.clone())
                    .or_insert(now_ms);
                if now_ms.saturating_sub(first_seen) >= ttl_ms {
                    expired_conversation_tabs.push((t, first_seen));
                }
            }
        }
    }

    // Oldest-first deterministic ordering for expired conversation tabs.
    expired_conversation_tabs.sort_by_key(|(t, ts)| (*ts, t.id.as_str()));

    let mut tabs_to_close: Vec<String> = expired_conversation_tabs
        .into_iter()
        .map(|(t, _)| t.id.clone())
        .collect();

    // Keep 1 idle bare /app tab (preferring the most recently used one); close excess bare /app tabs.
    if idle_bare_tabs.len() > 1 {
        idle_bare_tabs.sort_by_key(|(idx, _, last_used)| (std::cmp::Reverse(*last_used), *idx));
        for (_, t, _) in idle_bare_tabs.into_iter().skip(1) {
            tabs_to_close.push(t.id.clone());
        }
    }

    if tabs_to_close.is_empty() {
        return IdleTabSweepPlan::default();
    }

    let remaining_after_close = page_targets.len().saturating_sub(tabs_to_close.len());
    IdleTabSweepPlan {
        need_keepalive_bare_tab: remaining_after_close == 0,
        tabs_to_close,
    }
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
        let Ok(_lock) = FileLock::acquire(self.lock_path(), Duration::from_secs(5)) else {
            return self.read_unlocked().tabs;
        };
        self.read_unlocked().tabs
    }

    pub fn find_live_tab_for_session(
        &self,
        session_id: &str,
        live_target_ids: &HashSet<String>,
    ) -> Option<ManagedTab> {
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5)).ok();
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
        self.plan_evictions_excluding(live_target_ids, max_open_tabs, &HashSet::new(), true)
    }

    pub fn plan_evictions_excluding(
        &self,
        live_target_ids: &HashSet<String>,
        max_open_tabs: usize,
        protected_target_ids: &HashSet<String>,
        reserve_new_slot: bool,
    ) -> Result<Vec<String>, String> {
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut state = self.read_unlocked();
        state.tabs.retain(|t| live_target_ids.contains(&t.target_id));
        let evict = select_tabs_to_evict_excluding(
            &state.tabs,
            live_target_ids,
            max_open_tabs,
            protected_target_ids,
            reserve_new_slot,
        );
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
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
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

    /// Register or refresh a tab from `show-chrome` with `busy: false` if new,
    /// while preserving `busy: true` if an active ACP turn is currently streaming in that tab.
    pub fn touch_or_register_idle(
        &self,
        target_id: &str,
        session_id: &str,
        url: &str,
        live_target_ids: Option<&HashSet<String>>,
    ) -> Result<(), String> {
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
        let mut state = self.read_unlocked();
        if let Some(live) = live_target_ids {
            state
                .tabs
                .retain(|t| live.contains(&t.target_id) || t.target_id == target_id);
        }
        let now = now_millis();
        if let Some(existing) = state.tabs.iter_mut().find(|t| t.target_id == target_id) {
            existing.url = url.to_string();
            existing.last_used_ms = now;
            if existing.session_id.is_empty() || existing.session_id.starts_with("show-chrome") {
                existing.session_id = session_id.to_string();
            }
            // Deliberately preserve `existing.busy` so focusing an active tab never clears busy!
        } else {
            state.tabs.push(ManagedTab {
                target_id: target_id.to_string(),
                session_id: session_id.to_string(),
                url: url.to_string(),
                last_used_ms: now,
                busy: false,
            });
        }
        self.write_unlocked(&state)
    }

    pub fn set_busy(&self, target_id: &str, busy: bool, url: Option<&str>) -> Result<(), String> {
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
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
        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(5))?;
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
        atomic_replace_file(&tmp, &path)
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
