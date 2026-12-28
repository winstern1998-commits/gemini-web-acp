use crate::cli::SyncDeletesArgs;
use crate::config::{resolve_sync_delete_grace_secs, DeliveryMode};
use crate::delete_audit::{
    extract_title_preview, format_audit_history, DeleteAuditLogger, DeleteAuditRecord,
    DeleteTrigger, DEFAULT_HISTORY_LIMIT,
};
use crate::gemini_web::{
    extract_gemini_chat_id, DeleteConversationOutcome, GeminiWebManager,
};
use crate::lock::{atomic_replace_file, FileLock};
use crate::selectors::SelectorsConfig;
use crate::session::{now_secs, SessionRecord, SessionStore};
use crate::tab_pool::ManagedTabStore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

/// Default grace period (15 seconds) before a confirmed session missing from Orca's store
/// becomes eligible for Gemini Web deletion.
pub const DEFAULT_SYNC_DELETE_GRACE_SECS: u64 = 15;

/// Default minimum interval (5 minutes) between automatic background reconciliations.
pub const DEFAULT_BACKGROUND_SYNC_INTERVAL_SECS: u64 = 300;

/// Cross-process execution lock filename serializing delete reconciliation runs
/// across `watch-deletes`, ACP `auto_sync_deletes`, and CLI `sync-deletes`.
pub const SYNC_DELETES_RUN_LOCK_FILE: &str = "sync-deletes-run.lock";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteCandidate {
    pub session_id: String,
    pub orca_session_id: String,
    pub conversation_url: String,
    pub chat_id: String,
    pub orca_confirmed_present: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncDeletesPlan {
    pub candidates: Vec<DeleteCandidate>,
    pub confirm_present_session_ids: Vec<String>,
    pub skipped_no_orca_id: usize,
    pub skipped_no_conversation_url: usize,
    pub skipped_still_in_orca: usize,
    pub skipped_busy: usize,
    pub skipped_within_grace: usize,
    pub skipped_unconfirmed_present: usize,
    pub skipped_shared_chat_id: usize,
    /// Minimum remaining grace seconds among confirmed, non-shared sessions that are
    /// missing from Orca and skipped solely due to still being inside `grace_secs`.
    pub next_grace_retry_secs: Option<u64>,
    pub aborted_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeletedSessionEntry {
    pub session_id: String,
    pub orca_session_id: String,
    pub conversation_url: String,
    pub chat_id: String,
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedDeleteEntry {
    pub session_id: String,
    pub orca_session_id: String,
    pub conversation_url: String,
    pub chat_id: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncDeletesReport {
    pub dry_run: bool,
    pub orca_db_path: String,
    pub orca_session_count: usize,
    pub total_local_sessions: usize,
    pub confirmed_present_marked: usize,
    pub candidates: Vec<DeleteCandidate>,
    pub deleted: Vec<DeletedSessionEntry>,
    pub failed: Vec<FailedDeleteEntry>,
    pub skipped_no_orca_id: usize,
    pub skipped_no_conversation_url: usize,
    pub skipped_still_in_orca: usize,
    pub skipped_busy: usize,
    pub skipped_within_grace: usize,
    pub skipped_unconfirmed_present: usize,
    pub skipped_shared_chat_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_grace_retry_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SyncDeletesState {
    #[serde(default)]
    last_run_secs: u64,
}

/// Pure, fail-closed reconciliation planner.
///
/// Safety guarantees:
/// 1. Fail-closed: if `orca_session_ids` is empty, aborts immediately with 0 candidates.
/// 2. Only considers records that have BOTH a non-empty `orca_session_id` AND a valid
///    Gemini Web conversation URL (`/app/<chat_id>`).
/// 3. Never deletes any session whose `session_id` is in `busy_session_ids`.
/// 4. Never deletes any session younger than `grace_secs` (measured from `max(created_at, updated_at)`).
/// 5. Fail-closed confirmation guard: never deletes any session unless `orca_confirmed_present`
///    was previously observed as `true` (confirming the `orca_session_id` actually existed in Orca's DB).
/// 6. Never deletes a `chat_id` that is also referenced by any protected record
///    (present in Orca, non-Orca, unconfirmed, or busy).
pub fn plan_sync_deletes(
    sessions: &[SessionRecord],
    orca_session_ids: &HashSet<String>,
    busy_session_ids: &HashSet<String>,
    now: u64,
    grace_secs: u64,
) -> SyncDeletesPlan {
    let mut plan = SyncDeletesPlan::default();

    if orca_session_ids.is_empty() {
        plan.aborted_reason = Some(
            "Orca local session store returned 0 sessions; aborting reconciliation (fail-closed)"
                .to_string(),
        );
        return plan;
    }

    // Build set of chat_ids owned by any protected session (present in Orca, non-Orca, or busy)
    let mut protected_chat_ids: HashSet<String> = HashSet::new();
    for rec in sessions {
        let Some(chat_id) = rec
            .conversation_url
            .as_deref()
            .and_then(extract_gemini_chat_id)
        else {
            continue;
        };
        let is_non_orca = rec
            .orca_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none();
        let is_present_in_orca = rec
            .orca_session_id
            .as_deref()
            .map(str::trim)
            .map(|id| orca_session_ids.contains(id))
            .unwrap_or(false);
        let is_busy = busy_session_ids.contains(&rec.session_id);
        let is_unconfirmed = !rec.orca_confirmed_present;
        if is_non_orca || is_present_in_orca || is_busy || is_unconfirmed {
            protected_chat_ids.insert(chat_id);
        }
    }

    for rec in sessions {
        let Some(orca_id) = rec
            .orca_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            plan.skipped_no_orca_id += 1;
            continue;
        };

        let Some(conv_url) = rec.conversation_url.as_deref() else {
            plan.skipped_no_conversation_url += 1;
            continue;
        };
        let Some(chat_id) = extract_gemini_chat_id(conv_url) else {
            plan.skipped_no_conversation_url += 1;
            continue;
        };

        if orca_session_ids.contains(orca_id) {
            plan.skipped_still_in_orca += 1;
            if !rec.orca_confirmed_present {
                plan.confirm_present_session_ids
                    .push(rec.session_id.clone());
            }
            continue;
        }

        if busy_session_ids.contains(&rec.session_id) {
            plan.skipped_busy += 1;
            continue;
        }

        let last_activity = rec.updated_at_secs.max(rec.created_at_secs);
        let elapsed = now.saturating_sub(last_activity);
        if elapsed < grace_secs {
            plan.skipped_within_grace += 1;
            if rec.orca_confirmed_present && !protected_chat_ids.contains(&chat_id) {
                let remaining = grace_secs.saturating_sub(elapsed);
                plan.next_grace_retry_secs = Some(match plan.next_grace_retry_secs {
                    Some(cur) => cur.min(remaining),
                    None => remaining,
                });
            }
            continue;
        }

        if !rec.orca_confirmed_present {
            plan.skipped_unconfirmed_present += 1;
            continue;
        }

        if protected_chat_ids.contains(&chat_id) {
            plan.skipped_shared_chat_id += 1;
            continue;
        }

        plan.candidates.push(DeleteCandidate {
            session_id: rec.session_id.clone(),
            orca_session_id: orca_id.to_string(),
            conversation_url: conv_url.to_string(),
            chat_id,
            orca_confirmed_present: rec.orca_confirmed_present,
        });
    }

    plan
}

// Assumption: ORCA-A03 (see docs/ORCA_ASSUMPTIONS.md)
/// Resolve Orca's authoritative local session SQLite database path.
/// Priority: explicit override -> `GEMINI_WEB_ACP_ORCA_DB` env var -> `%APPDATA%\orca\agent-session-domain.db`.
pub fn resolve_orca_db_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Ok(env_p) = std::env::var("GEMINI_WEB_ACP_ORCA_DB") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    default_orca_db_path()
}

pub fn default_orca_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed).join("orca"));
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join("AppData")
                        .join("Roaming")
                        .join("orca"),
                );
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let mac = PathBuf::from(&home)
                .join("Library")
                .join("Application Support")
                .join("orca");
            if mac.exists() {
                return Some(mac);
            }
            return Some(PathBuf::from(home).join(".config").join("orca"));
        }
        None
    }
}

pub fn default_orca_db_path() -> Option<PathBuf> {
    default_orca_dir().map(|d| d.join("agent-session-domain.db"))
}

/// Resolve Orca's active profile `profile-state.db` path inside a given Orca data directory,
/// reading `orca-profile-index.json` -> `activeProfileId` (default `"local-default"`).
pub fn resolve_orca_profile_db_path_in_dir(orca_dir: &Path) -> PathBuf {
    let index_path = orca_dir.join("orca-profile-index.json");
    let active_profile_id = std::fs::read_to_string(&index_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|val| {
            val.get("activeProfileId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "local-default".to_string());
    orca_dir
        .join("profiles")
        .join(active_profile_id)
        .join("profile-state.db")
}

/// Resolve Orca's active `profile-state.db` path.
/// Priority: explicit override -> `GEMINI_WEB_ACP_ORCA_PROFILE_DB` env var ->
/// `%APPDATA%\orca\profiles\<activeProfileId>\profile-state.db`.
pub fn resolve_orca_profile_db_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Ok(env_p) = std::env::var("GEMINI_WEB_ACP_ORCA_PROFILE_DB") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    default_orca_dir().map(|d| resolve_orca_profile_db_path_in_dir(&d))
}

/// Authoritative active tab resolved from Orca's `profile-state.db` (`workspaceSession` domain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrcaActiveTab {
    AgentSession {
        worktree_id: String,
        tab_id: String,
        orca_session_id: String,
        agent_hint: Option<String>,
    },
    NonAgentTab {
        worktree_id: String,
        tab_id: String,
        content_type: String,
    },
}

/// Authoritative session metadata from Orca's `agent-session-domain.db` (`agent_session_records`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaSessionRecordInfo {
    pub session_id: String,
    pub provider: Option<String>,
    pub adopted_native_id: Option<String>,
}

/// Strictly read-only lookup of the currently focused tab for `worktree_override` (or
/// `["activeWorktreeId"]` when omitted / `"active"`) in Orca's `profile-state.db`.
pub fn query_orca_active_tab(
    profile_db_path: &Path,
    worktree_override: Option<&str>,
) -> Result<Option<OrcaActiveTab>, String> {
    if !profile_db_path.is_file() {
        return Err(format!(
            "Orca profile-state.db not found at '{}'",
            profile_db_path.display()
        ));
    }
    query_orca_active_tab_platform(profile_db_path, worktree_override)
}

/// Strictly read-only lookup of a single session's authoritative `provider` and
/// `adopted_native_id` from Orca's `agent-session-domain.db`.
pub fn query_orca_session_record(
    db_path: &Path,
    orca_session_id: &str,
) -> Result<Option<OrcaSessionRecordInfo>, String> {
    let trimmed = orca_session_id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !db_path.is_file() {
        return Err(format!(
            "Orca session DB not found at '{}'",
            db_path.display()
        ));
    }
    query_orca_session_record_platform(db_path, trimmed)
}

/// Read-only query of all existing Orca session IDs from Orca's `agent-session-domain.db`
/// (`SELECT session_id FROM agent_session_records`).
///
/// Strictly read-only (`SQLITE_OPEN_READONLY | SQLITE_OPEN_URI` with `?mode=ro`).
/// Fail-closed: returns `Err(...)` if the DB is missing, unreadable, locked, or returns 0 rows.
pub fn query_orca_session_ids(db_path: &Path) -> Result<HashSet<String>, String> {
    if !db_path.is_file() {
        return Err(format!(
            "Orca session DB not found at '{}'",
            db_path.display()
        ));
    }
    let ids = query_orca_session_ids_platform(db_path)?;
    if ids.is_empty() {
        return Err(format!(
            "Orca session DB '{}' returned 0 sessions (fail-closed)",
            db_path.display()
        ));
    }
    Ok(ids)
}

/// Fast, strictly read-only single-row check verifying whether `orca_session_id` exists in
/// Orca's `agent-session-domain.db` (`SELECT 1 FROM agent_session_records WHERE session_id = ?1 LIMIT 1`).
///
/// Returns `Ok(true)` if present, `Ok(false)` if absent, or `Err(...)` if the DB is missing/unreadable.
pub fn check_orca_session_exists(db_path: &Path, orca_session_id: &str) -> Result<bool, String> {
    let trimmed = orca_session_id.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    if !db_path.is_file() {
        return Err(format!(
            "Orca session DB not found at '{}'",
            db_path.display()
        ));
    }
    check_orca_session_exists_platform(db_path, trimmed)
}

/// Strictly read-only lookup of each requested candidate ID's latest real chat activity
/// timestamp (ms) from Orca's `agent-session-domain.db`:
/// 1. Maps each candidate ID (`session_id` OR `adopted_native_id`) to its canonical
///    `orca_session_id` via `agent_session_records`.
/// 2. Ranks strictly by `journal_chat_state.last_activity_at` (NEVER `record_json.updatedAt`,
///    which is continuously rewritten every 10-20s by ACP lease renewals).
///
/// Fail-open for callers: returns `Ok(map)` for any matched IDs, or `Err(...)` if the DB is absent/unreadable.
pub fn query_orca_session_activity_ms(
    db_path: &Path,
    candidate_ids: &[String],
) -> Result<HashMap<String, u64>, String> {
    if candidate_ids.is_empty() {
        return Ok(HashMap::new());
    }
    if !db_path.is_file() {
        return Err(format!(
            "Orca session DB not found at '{}'",
            db_path.display()
        ));
    }
    query_orca_session_activity_ms_platform(db_path, candidate_ids)
}

/// Fail-open instant presence confirmation helper.
///
/// Given a session that already has a non-empty `orca_session_id` and `conversation_url`,
/// verifies that exact `orca_session_id` in Orca's SQLite DB and immediately sets
/// `orca_confirmed_present = true` in `SessionStore`. Never blocks or fails callers on DB errors.
pub fn confirm_session_presence_now(
    store: &SessionStore,
    session_id: &str,
    orca_session_id: &str,
    orca_db_override: Option<&Path>,
) -> bool {
    let trimmed = orca_session_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(db_path) = resolve_orca_db_path(orca_db_override) else {
        return false;
    };
    if !db_path.is_file() {
        return false;
    }
    match check_orca_session_exists(&db_path, trimmed) {
        Ok(true) => match store.mark_orca_confirmed_present(session_id) {
            Ok(changed) => changed,
            Err(e) => {
                eprintln!(
                    "[gemini-web-acp] warning: confirmed Orca session '{}' but failed updating sessions.json: {}",
                    trimmed, e
                );
                false
            }
        },
        Ok(false) => false,
        Err(e) => {
            eprintln!(
                "[gemini-web-acp] warning: instant Orca presence check failed (fail-open) for '{}': {}",
                trimmed, e
            );
            false
        }
    }
}

#[cfg(windows)]
fn encode_sqlite_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str("file:");
    for b in raw.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(*b as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out.push_str("?mode=ro");
    out
}

#[cfg(windows)]
fn query_orca_session_ids_platform(db_path: &Path) -> Result<HashSet<String>, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;

    type Sqlite3OpenV2 = unsafe extern "C" fn(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    type Sqlite3BusyTimeout = unsafe extern "C" fn(db: *mut c_void, ms: c_int) -> c_int;
    type Sqlite3PrepareV2 = unsafe extern "C" fn(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    type Sqlite3Step = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ColumnText = unsafe extern "C" fn(stmt: *mut c_void, i_col: c_int) -> *const c_char;
    type Sqlite3Finalize = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(db: *mut c_void) -> c_int;
    type Sqlite3Errmsg = unsafe extern "C" fn(db: *mut c_void) -> *const c_char;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll_name = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll_name.as_ptr());
        if hmod.is_null() {
            return Err("Failed to load Windows built-in winsqlite3.dll".to_string());
        }

        struct DllGuard(*mut c_void);
        impl Drop for DllGuard {
            fn drop(&mut self) {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = GetProcAddress(hmod, cname.as_ptr());
                if ptr.is_null() {
                    return Err(format!("winsqlite3.dll missing symbol '{}'", $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }

        let sqlite3_open_v2: Sqlite3OpenV2 = load_sym!("sqlite3_open_v2", Sqlite3OpenV2);
        let sqlite3_busy_timeout: Sqlite3BusyTimeout =
            load_sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout);
        let sqlite3_prepare_v2: Sqlite3PrepareV2 =
            load_sym!("sqlite3_prepare_v2", Sqlite3PrepareV2);
        let sqlite3_step: Sqlite3Step = load_sym!("sqlite3_step", Sqlite3Step);
        let sqlite3_column_text: Sqlite3ColumnText =
            load_sym!("sqlite3_column_text", Sqlite3ColumnText);
        let sqlite3_finalize: Sqlite3Finalize = load_sym!("sqlite3_finalize", Sqlite3Finalize);
        let sqlite3_close: Sqlite3Close = load_sym!("sqlite3_close", Sqlite3Close);
        let sqlite3_errmsg: Sqlite3Errmsg = load_sym!("sqlite3_errmsg", Sqlite3Errmsg);

        let uri = encode_sqlite_uri_path(db_path);
        let c_uri = CString::new(uri)
            .map_err(|e| format!("Invalid Orca DB path '{}': {}", db_path.display(), e))?;

        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = sqlite3_open_v2(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        );
        if rc != SQLITE_OK || db.is_null() {
            let msg = if !db.is_null() {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                sqlite3_close(db);
                err
            } else {
                format!("sqlite3_open_v2 returned code {}", rc)
            };
            return Err(format!(
                "Failed to open Orca DB '{}' read-only: {}",
                db_path.display(),
                msg
            ));
        }

        struct DbGuard {
            db: *mut c_void,
            close: Sqlite3Close,
        }
        impl Drop for DbGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.close)(self.db);
                }
            }
        }
        let _db_guard = DbGuard {
            db,
            close: sqlite3_close,
        };

        sqlite3_busy_timeout(db, 1500);

        let sql = CString::new("SELECT session_id FROM agent_session_records").unwrap();
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let prep_rc = sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if prep_rc != SQLITE_OK || stmt.is_null() {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to query agent_session_records in '{}': {}",
                db_path.display(),
                err
            ));
        }

        struct StmtGuard {
            stmt: *mut c_void,
            finalize: Sqlite3Finalize,
        }
        impl Drop for StmtGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.finalize)(self.stmt);
                }
            }
        }
        let _stmt_guard = StmtGuard {
            stmt,
            finalize: sqlite3_finalize,
        };

        let mut ids = HashSet::new();
        loop {
            let step_rc = sqlite3_step(stmt);
            if step_rc == SQLITE_ROW {
                let ptr = sqlite3_column_text(stmt, 0);
                if !ptr.is_null() {
                    let s = CStr::from_ptr(ptr).to_string_lossy().trim().to_string();
                    if !s.is_empty() {
                        ids.insert(s);
                    }
                }
            } else if step_rc == SQLITE_DONE {
                break;
            } else {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                return Err(format!(
                    "SQLite step error reading '{}': {} (rc={})",
                    db_path.display(),
                    err,
                    step_rc
                ));
            }
        }

        Ok(ids)
    }
}

#[cfg(not(windows))]
fn query_orca_session_ids_platform(db_path: &Path) -> Result<HashSet<String>, String> {
    let out = std::process::Command::new("sqlite3")
        .arg("-readonly")
        .arg(db_path)
        .arg("SELECT session_id FROM agent_session_records;")
        .output()
        .map_err(|e| format!("Failed to invoke sqlite3 CLI: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "sqlite3 exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let ids: HashSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Ok(ids)
}

#[cfg(windows)]
fn check_orca_session_exists_platform(db_path: &Path, orca_session_id: &str) -> Result<bool, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;

    type Sqlite3OpenV2 = unsafe extern "C" fn(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    type Sqlite3BusyTimeout = unsafe extern "C" fn(db: *mut c_void, ms: c_int) -> c_int;
    type Sqlite3PrepareV2 = unsafe extern "C" fn(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    type Sqlite3BindText = unsafe extern "C" fn(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: isize,
    ) -> c_int;
    type Sqlite3Step = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Finalize = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(db: *mut c_void) -> c_int;
    type Sqlite3Errmsg = unsafe extern "C" fn(db: *mut c_void) -> *const c_char;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll_name = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll_name.as_ptr());
        if hmod.is_null() {
            return Err("Failed to load Windows built-in winsqlite3.dll".to_string());
        }
        struct DllGuard(*mut c_void);
        impl Drop for DllGuard {
            fn drop(&mut self) {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = GetProcAddress(hmod, cname.as_ptr());
                if ptr.is_null() {
                    return Err(format!("winsqlite3.dll missing symbol '{}'", $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }

        let sqlite3_open_v2: Sqlite3OpenV2 = load_sym!("sqlite3_open_v2", Sqlite3OpenV2);
        let sqlite3_busy_timeout: Sqlite3BusyTimeout =
            load_sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout);
        let sqlite3_prepare_v2: Sqlite3PrepareV2 =
            load_sym!("sqlite3_prepare_v2", Sqlite3PrepareV2);
        let sqlite3_bind_text: Sqlite3BindText = load_sym!("sqlite3_bind_text", Sqlite3BindText);
        let sqlite3_step: Sqlite3Step = load_sym!("sqlite3_step", Sqlite3Step);
        let sqlite3_finalize: Sqlite3Finalize = load_sym!("sqlite3_finalize", Sqlite3Finalize);
        let sqlite3_close: Sqlite3Close = load_sym!("sqlite3_close", Sqlite3Close);
        let sqlite3_errmsg: Sqlite3Errmsg = load_sym!("sqlite3_errmsg", Sqlite3Errmsg);

        let uri = encode_sqlite_uri_path(db_path);
        let c_uri = CString::new(uri)
            .map_err(|e| format!("Invalid Orca DB path '{}': {}", db_path.display(), e))?;

        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = sqlite3_open_v2(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        );
        if rc != SQLITE_OK || db.is_null() {
            let msg = if !db.is_null() {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                sqlite3_close(db);
                err
            } else {
                format!("sqlite3_open_v2 returned code {}", rc)
            };
            return Err(format!(
                "Failed to open Orca DB '{}' read-only: {}",
                db_path.display(),
                msg
            ));
        }

        struct DbGuard {
            db: *mut c_void,
            close: Sqlite3Close,
        }
        impl Drop for DbGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.close)(self.db);
                }
            }
        }
        let _db_guard = DbGuard {
            db,
            close: sqlite3_close,
        };

        sqlite3_busy_timeout(db, 500);

        let sql =
            CString::new("SELECT 1 FROM agent_session_records WHERE session_id = ?1 LIMIT 1")
                .unwrap();
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let prep_rc = sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if prep_rc != SQLITE_OK || stmt.is_null() {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to prepare presence query in '{}': {}",
                db_path.display(),
                err
            ));
        }

        struct StmtGuard {
            stmt: *mut c_void,
            finalize: Sqlite3Finalize,
        }
        impl Drop for StmtGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.finalize)(self.stmt);
                }
            }
        }
        let _stmt_guard = StmtGuard {
            stmt,
            finalize: sqlite3_finalize,
        };

        // SQLITE_TRANSIENT (-1) copies the bound string bytes safely
        let bind_rc = sqlite3_bind_text(
            stmt,
            1,
            orca_session_id.as_ptr() as *const c_char,
            orca_session_id.len() as c_int,
            -1isize,
        );
        if bind_rc != SQLITE_OK {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to bind session_id in '{}': {}",
                db_path.display(),
                err
            ));
        }

        let step_rc = sqlite3_step(stmt);
        if step_rc == SQLITE_ROW {
            Ok(true)
        } else if step_rc == SQLITE_DONE {
            Ok(false)
        } else {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            Err(format!(
                "SQLite step error checking presence in '{}': {} (rc={})",
                db_path.display(),
                err,
                step_rc
            ))
        }
    }
}

#[cfg(not(windows))]
fn check_orca_session_exists_platform(db_path: &Path, orca_session_id: &str) -> Result<bool, String> {
    if orca_session_id.contains('\0') {
        return Ok(false);
    }
    let escaped = orca_session_id.replace('\'', "''");
    let query = format!(
        "SELECT 1 FROM agent_session_records WHERE session_id = '{}' LIMIT 1;",
        escaped
    );
    let out = std::process::Command::new("sqlite3")
        .arg("-readonly")
        .arg(db_path)
        .arg(&query)
        .output()
        .map_err(|e| format!("Failed to invoke sqlite3 CLI: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "sqlite3 exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

fn parse_orca_active_tab_parts(
    worktree_id: String,
    active_group_val: Option<serde_json::Value>,
    tab_groups_val: Option<serde_json::Value>,
    unified_tabs_val: Option<serde_json::Value>,
) -> Option<OrcaActiveTab> {
    let group_id = active_group_val
        .as_ref()
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let groups = tab_groups_val.as_ref()?.as_array()?;
    let target_group = group_id
        .and_then(|gid| {
            groups
                .iter()
                .find(|g| g.get("id").and_then(|v| v.as_str()).map(str::trim) == Some(gid))
        })
        .or_else(|| groups.first())?;

    let active_tab_id = target_group
        .get("activeTabId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let tabs = unified_tabs_val.as_ref()?.as_array()?;
    let tab = tabs
        .iter()
        .find(|t| t.get("id").and_then(|v| v.as_str()).map(str::trim) == Some(active_tab_id.as_str()))?;

    let content_type = tab
        .get("contentType")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    if content_type != "agent-session" {
        return Some(OrcaActiveTab::NonAgentTab {
            worktree_id,
            tab_id: active_tab_id,
            content_type,
        });
    }

    let orca_session_id = tab
        .get("entityId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let agent_hint = tab
        .get("agentSessionAgent")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Some(OrcaActiveTab::AgentSession {
        worktree_id,
        tab_id: active_tab_id,
        orca_session_id,
        agent_hint,
    })
}

#[cfg(windows)]
fn query_orca_active_tab_platform(
    profile_db_path: &Path,
    worktree_override: Option<&str>,
) -> Result<Option<OrcaActiveTab>, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;

    type Sqlite3OpenV2 = unsafe extern "C" fn(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    type Sqlite3BusyTimeout = unsafe extern "C" fn(db: *mut c_void, ms: c_int) -> c_int;
    type Sqlite3PrepareV2 = unsafe extern "C" fn(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    type Sqlite3BindText = unsafe extern "C" fn(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: isize,
    ) -> c_int;
    type Sqlite3Step = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ColumnText = unsafe extern "C" fn(stmt: *mut c_void, i_col: c_int) -> *const c_char;
    type Sqlite3Reset = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ClearBindings = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Finalize = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(db: *mut c_void) -> c_int;
    type Sqlite3Errmsg = unsafe extern "C" fn(db: *mut c_void) -> *const c_char;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll_name = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll_name.as_ptr());
        if hmod.is_null() {
            return Err("Failed to load Windows built-in winsqlite3.dll".to_string());
        }
        struct DllGuard(*mut c_void);
        impl Drop for DllGuard {
            fn drop(&mut self) {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = GetProcAddress(hmod, cname.as_ptr());
                if ptr.is_null() {
                    return Err(format!("winsqlite3.dll missing symbol '{}'", $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }

        let sqlite3_open_v2: Sqlite3OpenV2 = load_sym!("sqlite3_open_v2", Sqlite3OpenV2);
        let sqlite3_busy_timeout: Sqlite3BusyTimeout =
            load_sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout);
        let sqlite3_prepare_v2: Sqlite3PrepareV2 =
            load_sym!("sqlite3_prepare_v2", Sqlite3PrepareV2);
        let sqlite3_bind_text: Sqlite3BindText = load_sym!("sqlite3_bind_text", Sqlite3BindText);
        let sqlite3_step: Sqlite3Step = load_sym!("sqlite3_step", Sqlite3Step);
        let sqlite3_column_text: Sqlite3ColumnText =
            load_sym!("sqlite3_column_text", Sqlite3ColumnText);
        let sqlite3_reset: Sqlite3Reset = load_sym!("sqlite3_reset", Sqlite3Reset);
        let sqlite3_clear_bindings: Sqlite3ClearBindings =
            load_sym!("sqlite3_clear_bindings", Sqlite3ClearBindings);
        let sqlite3_finalize: Sqlite3Finalize = load_sym!("sqlite3_finalize", Sqlite3Finalize);
        let sqlite3_close: Sqlite3Close = load_sym!("sqlite3_close", Sqlite3Close);
        let sqlite3_errmsg: Sqlite3Errmsg = load_sym!("sqlite3_errmsg", Sqlite3Errmsg);

        let uri = encode_sqlite_uri_path(profile_db_path);
        let c_uri = CString::new(uri).map_err(|e| {
            format!(
                "Invalid Orca profile DB path '{}': {}",
                profile_db_path.display(),
                e
            )
        })?;

        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = sqlite3_open_v2(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        );
        if rc != SQLITE_OK || db.is_null() {
            let msg = if !db.is_null() {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                sqlite3_close(db);
                err
            } else {
                format!("sqlite3_open_v2 returned code {}", rc)
            };
            return Err(format!(
                "Failed to open Orca profile DB '{}' read-only: {}",
                profile_db_path.display(),
                msg
            ));
        }

        struct DbGuard {
            db: *mut c_void,
            close: Sqlite3Close,
        }
        impl Drop for DbGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.close)(self.db);
                }
            }
        }
        let _db_guard = DbGuard {
            db,
            close: sqlite3_close,
        };
        sqlite3_busy_timeout(db, 500);

        let sql = CString::new(
            "SELECT payload FROM profile_state_document_parts WHERE domain = 'workspaceSession' AND part_key = ?1 LIMIT 1",
        )
        .unwrap();
        let mut stmt: *mut c_void = std::ptr::null_mut();
        let prep_rc = sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if prep_rc != SQLITE_OK || stmt.is_null() {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to prepare workspaceSession query in '{}': {}",
                profile_db_path.display(),
                err
            ));
        }
        struct StmtGuard {
            stmt: *mut c_void,
            finalize: Sqlite3Finalize,
        }
        impl Drop for StmtGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.finalize)(self.stmt);
                }
            }
        }
        let _stmt_guard = StmtGuard {
            stmt,
            finalize: sqlite3_finalize,
        };

        let read_part = |part_key: &str| -> Option<serde_json::Value> {
            sqlite3_reset(stmt);
            sqlite3_clear_bindings(stmt);
            if sqlite3_bind_text(
                stmt,
                1,
                part_key.as_ptr() as *const c_char,
                part_key.len() as c_int,
                -1isize,
            ) != SQLITE_OK
            {
                return None;
            }
            if sqlite3_step(stmt) != SQLITE_ROW {
                return None;
            }
            let ptr = sqlite3_column_text(stmt, 0);
            if ptr.is_null() {
                return None;
            }
            let raw = CStr::from_ptr(ptr).to_string_lossy();
            serde_json::from_str(&raw).ok()
        };

        let explicit_worktree = worktree_override
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("active"))
            .map(str::to_string);

        let worktree_id = match explicit_worktree {
            Some(wt) => wt,
            None => match read_part(r#"["activeWorktreeId"]"#)
                .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            {
                Some(wt) => wt,
                None => return Ok(None),
            },
        };

        let active_group_key =
            serde_json::to_string(&["activeGroupIdByWorktree", worktree_id.as_str()])
                .unwrap_or_default();
        let tab_groups_key =
            serde_json::to_string(&["tabGroups", worktree_id.as_str()]).unwrap_or_default();
        let unified_tabs_key =
            serde_json::to_string(&["unifiedTabs", worktree_id.as_str()]).unwrap_or_default();

        let active_group_val = read_part(&active_group_key);
        let tab_groups_val = read_part(&tab_groups_key);
        let unified_tabs_val = read_part(&unified_tabs_key);

        Ok(parse_orca_active_tab_parts(
            worktree_id,
            active_group_val,
            tab_groups_val,
            unified_tabs_val,
        ))
    }
}

#[cfg(not(windows))]
fn query_orca_active_tab_platform(
    profile_db_path: &Path,
    worktree_override: Option<&str>,
) -> Result<Option<OrcaActiveTab>, String> {
    let read_part = |part_key: &str| -> Result<Option<serde_json::Value>, String> {
        let escaped = part_key.replace('\'', "''");
        let query = format!(
            "SELECT payload FROM profile_state_document_parts WHERE domain = 'workspaceSession' AND part_key = '{}' LIMIT 1;",
            escaped
        );
        let out = std::process::Command::new("sqlite3")
            .arg("-readonly")
            .arg(profile_db_path)
            .arg(&query)
            .output()
            .map_err(|e| format!("Failed to invoke sqlite3 CLI: {}", e))?;
        if !out.status.success() {
            return Err(format!(
                "sqlite3 exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Ok(serde_json::from_str(trimmed).ok())
    };

    let explicit_worktree = worktree_override
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("active"))
        .map(str::to_string);

    let worktree_id = match explicit_worktree {
        Some(wt) => wt,
        None => match read_part(r#"["activeWorktreeId"]"#)?
            .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        {
            Some(wt) => wt,
            None => return Ok(None),
        },
    };

    let active_group_key =
        serde_json::to_string(&["activeGroupIdByWorktree", worktree_id.as_str()])
            .unwrap_or_default();
    let tab_groups_key =
        serde_json::to_string(&["tabGroups", worktree_id.as_str()]).unwrap_or_default();
    let unified_tabs_key =
        serde_json::to_string(&["unifiedTabs", worktree_id.as_str()]).unwrap_or_default();

    let active_group_val = read_part(&active_group_key)?;
    let tab_groups_val = read_part(&tab_groups_key)?;
    let unified_tabs_val = read_part(&unified_tabs_key)?;

    Ok(parse_orca_active_tab_parts(
        worktree_id,
        active_group_val,
        tab_groups_val,
        unified_tabs_val,
    ))
}

#[cfg(windows)]
fn query_orca_session_record_platform(
    db_path: &Path,
    orca_session_id: &str,
) -> Result<Option<OrcaSessionRecordInfo>, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;

    type Sqlite3OpenV2 = unsafe extern "C" fn(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    type Sqlite3BusyTimeout = unsafe extern "C" fn(db: *mut c_void, ms: c_int) -> c_int;
    type Sqlite3PrepareV2 = unsafe extern "C" fn(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    type Sqlite3BindText = unsafe extern "C" fn(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: isize,
    ) -> c_int;
    type Sqlite3Step = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ColumnText = unsafe extern "C" fn(stmt: *mut c_void, i_col: c_int) -> *const c_char;
    type Sqlite3Finalize = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(db: *mut c_void) -> c_int;
    type Sqlite3Errmsg = unsafe extern "C" fn(db: *mut c_void) -> *const c_char;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll_name = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll_name.as_ptr());
        if hmod.is_null() {
            return Err("Failed to load Windows built-in winsqlite3.dll".to_string());
        }
        struct DllGuard(*mut c_void);
        impl Drop for DllGuard {
            fn drop(&mut self) {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = GetProcAddress(hmod, cname.as_ptr());
                if ptr.is_null() {
                    return Err(format!("winsqlite3.dll missing symbol '{}'", $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }

        let sqlite3_open_v2: Sqlite3OpenV2 = load_sym!("sqlite3_open_v2", Sqlite3OpenV2);
        let sqlite3_busy_timeout: Sqlite3BusyTimeout =
            load_sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout);
        let sqlite3_prepare_v2: Sqlite3PrepareV2 =
            load_sym!("sqlite3_prepare_v2", Sqlite3PrepareV2);
        let sqlite3_bind_text: Sqlite3BindText = load_sym!("sqlite3_bind_text", Sqlite3BindText);
        let sqlite3_step: Sqlite3Step = load_sym!("sqlite3_step", Sqlite3Step);
        let sqlite3_column_text: Sqlite3ColumnText =
            load_sym!("sqlite3_column_text", Sqlite3ColumnText);
        let sqlite3_finalize: Sqlite3Finalize = load_sym!("sqlite3_finalize", Sqlite3Finalize);
        let sqlite3_close: Sqlite3Close = load_sym!("sqlite3_close", Sqlite3Close);
        let sqlite3_errmsg: Sqlite3Errmsg = load_sym!("sqlite3_errmsg", Sqlite3Errmsg);

        let uri = encode_sqlite_uri_path(db_path);
        let c_uri = CString::new(uri)
            .map_err(|e| format!("Invalid Orca DB path '{}': {}", db_path.display(), e))?;

        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = sqlite3_open_v2(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        );
        if rc != SQLITE_OK || db.is_null() {
            let msg = if !db.is_null() {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                sqlite3_close(db);
                err
            } else {
                format!("sqlite3_open_v2 returned code {}", rc)
            };
            return Err(format!(
                "Failed to open Orca DB '{}' read-only: {}",
                db_path.display(),
                msg
            ));
        }

        struct DbGuard {
            db: *mut c_void,
            close: Sqlite3Close,
        }
        impl Drop for DbGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.close)(self.db);
                }
            }
        }
        let _db_guard = DbGuard {
            db,
            close: sqlite3_close,
        };
        sqlite3_busy_timeout(db, 500);

        let primary_sql = CString::new(
            "SELECT session_id, json_extract(record_json, '$.provider'), adopted_native_id FROM agent_session_records WHERE session_id = ?1 LIMIT 1",
        )
        .unwrap();
        let fallback_sql = CString::new(
            "SELECT session_id, json_extract(record_json, '$.provider'), COALESCE(json_extract(record_json, '$.providerHandleChain[#-1].handle.nativeId'), json_extract(record_json, '$.providerHandleChain[#-1].handle.sessionId'), json_extract(record_json, '$.providerHandleChain[#-1].handle.threadId')) FROM agent_session_records WHERE session_id = ?1 LIMIT 1",
        )
        .unwrap();

        let mut stmt: *mut c_void = std::ptr::null_mut();
        let mut prep_rc =
            sqlite3_prepare_v2(db, primary_sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if prep_rc != SQLITE_OK || stmt.is_null() {
            stmt = std::ptr::null_mut();
            prep_rc =
                sqlite3_prepare_v2(db, fallback_sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        }
        if prep_rc != SQLITE_OK || stmt.is_null() {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to prepare session record query in '{}': {}",
                db_path.display(),
                err
            ));
        }
        struct StmtGuard {
            stmt: *mut c_void,
            finalize: Sqlite3Finalize,
        }
        impl Drop for StmtGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.finalize)(self.stmt);
                }
            }
        }
        let _stmt_guard = StmtGuard {
            stmt,
            finalize: sqlite3_finalize,
        };

        let bind_rc = sqlite3_bind_text(
            stmt,
            1,
            orca_session_id.as_ptr() as *const c_char,
            orca_session_id.len() as c_int,
            -1isize,
        );
        if bind_rc != SQLITE_OK {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            return Err(format!(
                "Failed to bind session_id in '{}': {}",
                db_path.display(),
                err
            ));
        }

        let step_rc = sqlite3_step(stmt);
        if step_rc == SQLITE_ROW {
            let read_col = |idx: c_int| -> Option<String> {
                let ptr = sqlite3_column_text(stmt, idx);
                if ptr.is_null() {
                    return None;
                }
                let s = CStr::from_ptr(ptr).to_string_lossy().trim().to_string();
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            };
            let session_id = read_col(0).unwrap_or_else(|| orca_session_id.to_string());
            let provider = read_col(1);
            let adopted_native_id = read_col(2);
            Ok(Some(OrcaSessionRecordInfo {
                session_id,
                provider,
                adopted_native_id,
            }))
        } else if step_rc == SQLITE_DONE {
            Ok(None)
        } else {
            let err = CStr::from_ptr(sqlite3_errmsg(db))
                .to_string_lossy()
                .into_owned();
            Err(format!(
                "SQLite step error querying session record in '{}': {} (rc={})",
                db_path.display(),
                err,
                step_rc
            ))
        }
    }
}

#[cfg(not(windows))]
fn query_orca_session_record_platform(
    db_path: &Path,
    orca_session_id: &str,
) -> Result<Option<OrcaSessionRecordInfo>, String> {
    if orca_session_id.contains('\0') {
        return Ok(None);
    }
    let escaped = orca_session_id.replace('\'', "''");
    let queries = [
        format!(
            "SELECT json_object('session_id', session_id, 'provider', json_extract(record_json, '$.provider'), 'adopted_native_id', adopted_native_id) FROM agent_session_records WHERE session_id = '{}' LIMIT 1;",
            escaped
        ),
        format!(
            "SELECT json_object('session_id', session_id, 'provider', json_extract(record_json, '$.provider'), 'adopted_native_id', COALESCE(json_extract(record_json, '$.providerHandleChain[#-1].handle.nativeId'), json_extract(record_json, '$.providerHandleChain[#-1].handle.sessionId'), json_extract(record_json, '$.providerHandleChain[#-1].handle.threadId'))) FROM agent_session_records WHERE session_id = '{}' LIMIT 1;",
            escaped
        ),
    ];
    let mut last_err = None;
    for q in &queries {
        let out = std::process::Command::new("sqlite3")
            .arg("-readonly")
            .arg(db_path)
            .arg(q)
            .output()
            .map_err(|e| format!("Failed to invoke sqlite3 CLI: {}", e))?;
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout);
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let val: serde_json::Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("Failed to parse sqlite3 JSON row: {}", e))?;
            let session_id = val
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(orca_session_id)
                .to_string();
            let provider = val
                .get("provider")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let adopted_native_id = val
                .get("adopted_native_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            return Ok(Some(OrcaSessionRecordInfo {
                session_id,
                provider,
                adopted_native_id,
            }));
        }
        last_err = Some(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Err(format!(
        "Failed querying agent_session_records: {}",
        last_err.unwrap_or_else(|| "unknown error".to_string())
    ))
}

#[cfg(windows)]
fn query_orca_session_activity_ms_platform(
    db_path: &Path,
    candidate_ids: &[String],
) -> Result<HashMap<String, u64>, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
    const SQLITE_OPEN_URI: c_int = 0x0000_0040;

    type Sqlite3OpenV2 = unsafe extern "C" fn(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    type Sqlite3BusyTimeout = unsafe extern "C" fn(db: *mut c_void, ms: c_int) -> c_int;
    type Sqlite3PrepareV2 = unsafe extern "C" fn(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    type Sqlite3BindText = unsafe extern "C" fn(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: isize,
    ) -> c_int;
    type Sqlite3Step = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ColumnText = unsafe extern "C" fn(stmt: *mut c_void, i_col: c_int) -> *const c_char;
    type Sqlite3ColumnInt64 = unsafe extern "C" fn(stmt: *mut c_void, i_col: c_int) -> i64;
    type Sqlite3Reset = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3ClearBindings = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Finalize = unsafe extern "C" fn(stmt: *mut c_void) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(db: *mut c_void) -> c_int;
    type Sqlite3Errmsg = unsafe extern "C" fn(db: *mut c_void) -> *const c_char;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll_name = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll_name.as_ptr());
        if hmod.is_null() {
            return Err("Failed to load Windows built-in winsqlite3.dll".to_string());
        }
        struct DllGuard(*mut c_void);
        impl Drop for DllGuard {
            fn drop(&mut self) {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
        let _dll_guard = DllGuard(hmod);

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let cname = CString::new($name).unwrap();
                let ptr = GetProcAddress(hmod, cname.as_ptr());
                if ptr.is_null() {
                    return Err(format!("winsqlite3.dll missing symbol '{}'", $name));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }

        let sqlite3_open_v2: Sqlite3OpenV2 = load_sym!("sqlite3_open_v2", Sqlite3OpenV2);
        let sqlite3_busy_timeout: Sqlite3BusyTimeout =
            load_sym!("sqlite3_busy_timeout", Sqlite3BusyTimeout);
        let sqlite3_prepare_v2: Sqlite3PrepareV2 =
            load_sym!("sqlite3_prepare_v2", Sqlite3PrepareV2);
        let sqlite3_bind_text: Sqlite3BindText = load_sym!("sqlite3_bind_text", Sqlite3BindText);
        let sqlite3_step: Sqlite3Step = load_sym!("sqlite3_step", Sqlite3Step);
        let sqlite3_column_text: Sqlite3ColumnText =
            load_sym!("sqlite3_column_text", Sqlite3ColumnText);
        let sqlite3_column_int64: Sqlite3ColumnInt64 =
            load_sym!("sqlite3_column_int64", Sqlite3ColumnInt64);
        let sqlite3_reset: Sqlite3Reset = load_sym!("sqlite3_reset", Sqlite3Reset);
        let sqlite3_clear_bindings: Sqlite3ClearBindings =
            load_sym!("sqlite3_clear_bindings", Sqlite3ClearBindings);
        let sqlite3_finalize: Sqlite3Finalize = load_sym!("sqlite3_finalize", Sqlite3Finalize);
        let sqlite3_close: Sqlite3Close = load_sym!("sqlite3_close", Sqlite3Close);
        let sqlite3_errmsg: Sqlite3Errmsg = load_sym!("sqlite3_errmsg", Sqlite3Errmsg);

        let uri = encode_sqlite_uri_path(db_path);
        let c_uri = CString::new(uri)
            .map_err(|e| format!("Invalid Orca DB path '{}': {}", db_path.display(), e))?;

        let mut db: *mut c_void = std::ptr::null_mut();
        let rc = sqlite3_open_v2(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        );
        if rc != SQLITE_OK || db.is_null() {
            let msg = if !db.is_null() {
                let err = CStr::from_ptr(sqlite3_errmsg(db))
                    .to_string_lossy()
                    .into_owned();
                sqlite3_close(db);
                err
            } else {
                format!("sqlite3_open_v2 returned code {}", rc)
            };
            return Err(format!(
                "Failed to open Orca DB '{}' read-only: {}",
                db_path.display(),
                msg
            ));
        }

        struct DbGuard {
            db: *mut c_void,
            close: Sqlite3Close,
        }
        impl Drop for DbGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.close)(self.db);
                }
            }
        }
        let _db_guard = DbGuard {
            db,
            close: sqlite3_close,
        };
        sqlite3_busy_timeout(db, 500);

        // Step 1: Map each candidate ID (orca_session_id OR adopted_native_id) -> canonical orca_session_id
        let sql_map_primary = CString::new(
            "SELECT session_id FROM agent_session_records WHERE session_id = ?1 OR adopted_native_id = ?1 LIMIT 1",
        )
        .unwrap();
        let sql_map_fallback = CString::new(
            "SELECT session_id FROM agent_session_records WHERE session_id = ?1 LIMIT 1",
        )
        .unwrap();
        let mut stmt_map: *mut c_void = std::ptr::null_mut();
        if sqlite3_prepare_v2(
            db,
            sql_map_primary.as_ptr(),
            -1,
            &mut stmt_map,
            std::ptr::null_mut(),
        ) != SQLITE_OK
            || stmt_map.is_null()
        {
            stmt_map = std::ptr::null_mut();
            let _ = sqlite3_prepare_v2(
                db,
                sql_map_fallback.as_ptr(),
                -1,
                &mut stmt_map,
                std::ptr::null_mut(),
            );
        }

        let mut canonical_pairs: Vec<(String, String)> = Vec::new();
        for sid in candidate_ids {
            let trimmed = sid.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut canonical = trimmed.to_string();
            if !stmt_map.is_null() {
                sqlite3_reset(stmt_map);
                sqlite3_clear_bindings(stmt_map);
                if sqlite3_bind_text(
                    stmt_map,
                    1,
                    trimmed.as_ptr() as *const c_char,
                    trimmed.len() as c_int,
                    -1isize,
                ) == SQLITE_OK
                    && sqlite3_step(stmt_map) == SQLITE_ROW
                {
                    let ptr = sqlite3_column_text(stmt_map, 0);
                    if !ptr.is_null() {
                        let mapped = CStr::from_ptr(ptr).to_string_lossy().trim().to_string();
                        if !mapped.is_empty() {
                            canonical = mapped;
                        }
                    }
                }
            }
            canonical_pairs.push((trimmed.to_string(), canonical));
        }
        if !stmt_map.is_null() {
            sqlite3_finalize(stmt_map);
        }

        let mut out = HashMap::new();

        // Step 2: Query strictly journal_chat_state.last_activity_at (NEVER record_json $.updatedAt,
        // which is rewritten every 10-20s by ACP lease renewals). Fail-open if table is absent.
        let sql_journal = CString::new(
            "SELECT COALESCE(last_activity_at, 0) FROM journal_chat_state WHERE session_id = ?1 LIMIT 1",
        )
        .unwrap();
        let mut stmt_j: *mut c_void = std::ptr::null_mut();
        if sqlite3_prepare_v2(
            db,
            sql_journal.as_ptr(),
            -1,
            &mut stmt_j,
            std::ptr::null_mut(),
        ) == SQLITE_OK
            && !stmt_j.is_null()
        {
            for (orig_id, canonical_id) in &canonical_pairs {
                sqlite3_reset(stmt_j);
                sqlite3_clear_bindings(stmt_j);
                if sqlite3_bind_text(
                    stmt_j,
                    1,
                    canonical_id.as_ptr() as *const c_char,
                    canonical_id.len() as c_int,
                    -1isize,
                ) == SQLITE_OK
                    && sqlite3_step(stmt_j) == SQLITE_ROW
                {
                    let ts = sqlite3_column_int64(stmt_j, 0);
                    if ts > 0 {
                        let ts_u64 = ts as u64;
                        let e1 = out.entry(orig_id.clone()).or_insert(0u64);
                        *e1 = (*e1).max(ts_u64);
                        let e2 = out.entry(canonical_id.clone()).or_insert(0u64);
                        *e2 = (*e2).max(ts_u64);
                    }
                }
            }
            sqlite3_finalize(stmt_j);
        }

        Ok(out)
    }
}

#[cfg(not(windows))]
fn query_orca_session_activity_ms_platform(
    db_path: &Path,
    candidate_ids: &[String],
) -> Result<HashMap<String, u64>, String> {
    let mut out = HashMap::new();
    for sid in candidate_ids {
        let trimmed = sid.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            continue;
        }
        let escaped = trimmed.replace('\'', "''");
        // 1. Resolve canonical orca_session_id (supporting both session_id and adopted_native_id)
        let mut canonical = trimmed.to_string();
        let map_queries = [
            format!(
                "SELECT session_id FROM agent_session_records WHERE session_id = '{}' OR adopted_native_id = '{}' LIMIT 1;",
                escaped, escaped
            ),
            format!(
                "SELECT session_id FROM agent_session_records WHERE session_id = '{}' LIMIT 1;",
                escaped
            ),
        ];
        for mq in &map_queries {
            if let Ok(res) = std::process::Command::new("sqlite3")
                .arg("-readonly")
                .arg(db_path)
                .arg(mq)
                .output()
            {
                if res.status.success() {
                    let mapped = String::from_utf8_lossy(&res.stdout).trim().to_string();
                    if !mapped.is_empty() {
                        canonical = mapped;
                    }
                    break;
                }
            }
        }
        // 2. Query strictly journal_chat_state.last_activity_at (NEVER record_json $.updatedAt)
        let canonical_escaped = canonical.replace('\'', "''");
        let query = format!(
            "SELECT COALESCE(last_activity_at, 0) FROM journal_chat_state WHERE session_id = '{}' LIMIT 1;",
            canonical_escaped
        );
        if let Ok(res) = std::process::Command::new("sqlite3")
            .arg("-readonly")
            .arg(db_path)
            .arg(&query)
            .output()
        {
            if res.status.success() {
                if let Ok(ts) = String::from_utf8_lossy(&res.stdout).trim().parse::<u64>() {
                    if ts > 0 {
                        let e1 = out.entry(trimmed.to_string()).or_insert(0u64);
                        *e1 = (*e1).max(ts);
                        let e2 = out.entry(canonical).or_insert(0u64);
                        *e2 = (*e2).max(ts);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Run Orca -> Gemini Web delete reconciliation (CLI trigger by default).
pub async fn execute_sync_deletes(
    args: &SyncDeletesArgs,
    extra_busy_sessions: &HashSet<String>,
) -> Result<SyncDeletesReport, String> {
    execute_sync_deletes_with_trigger(args, extra_busy_sessions, DeleteTrigger::CliSyncDeletes)
        .await
}

/// Run Orca -> Gemini Web delete reconciliation with an explicit audit `trigger`.
/// Serializes live runs across processes via `sync-deletes-run.lock`.
pub async fn execute_sync_deletes_with_trigger(
    args: &SyncDeletesArgs,
    extra_busy_sessions: &HashSet<String>,
    trigger: DeleteTrigger,
) -> Result<SyncDeletesReport, String> {
    execute_sync_deletes_with_trigger_and_lock_timeout(
        args,
        extra_busy_sessions,
        trigger,
        Duration::from_secs(5),
    )
    .await
}

/// Run Orca -> Gemini Web delete reconciliation with an explicit audit `trigger` and
/// configurable cross-process execution lock wait timeout.
pub async fn execute_sync_deletes_with_trigger_and_lock_timeout(
    args: &SyncDeletesArgs,
    extra_busy_sessions: &HashSet<String>,
    trigger: DeleteTrigger,
    lock_timeout: Duration,
) -> Result<SyncDeletesReport, String> {
    let _run_lock = if !args.dry_run {
        let lock_path = args.data_dir.join(SYNC_DELETES_RUN_LOCK_FILE);
        let lock = tokio::task::spawn_blocking(move || FileLock::acquire(lock_path, lock_timeout))
            .await
            .map_err(|e| format!("Sync-deletes lock task join error: {}", e))??;
        Some(lock)
    } else {
        None
    };

    let Some(orca_db_path) = resolve_orca_db_path(args.orca_db_path.as_deref()) else {
        return Err(
            "Could not resolve Orca agent-session-domain.db path (set --orca-db or GEMINI_WEB_ACP_ORCA_DB)"
                .to_string(),
        );
    };

    let db_path_clone = orca_db_path.clone();
    let orca_ids = tokio::task::spawn_blocking(move || query_orca_session_ids(&db_path_clone))
        .await
        .map_err(|e| format!("Orca DB query task join error: {}", e))??;

    let (store, sessions, plan, report) = prepare_sync_deletes_plan(
        args,
        orca_db_path.display().to_string(),
        &orca_ids,
        extra_busy_sessions,
    )?;

    if args.dry_run || plan.aborted_reason.is_some() || plan.candidates.is_empty() {
        return Ok(report);
    }

    let loaded = SelectorsConfig::load(args.selectors_path.as_deref(), &args.data_dir)?;
    let web = GeminiWebManager::new(
        args.cdp_url.clone(),
        args.data_dir.clone(),
        loaded.config,
        DeliveryMode::Final,
        false, // NEVER auto-launch Chrome just for sync-deletes
        120,
        60,
        6,
    );

    Ok(apply_sync_deletes_candidates(
        &store,
        &args.data_dir,
        &sessions,
        &plan,
        report,
        trigger,
        |session_id, conversation_url| {
            let web_ref = &web;
            async move {
                web_ref
                    .delete_conversation(&session_id, &conversation_url)
                    .await
                    .map_err(|e| e.to_string())
            }
        },
    )
    .await)
}

/// Testable reconciliation entrypoint using an injected `orca_ids` set and remote `deleter`.
pub async fn execute_sync_deletes_with_deleter<F, Fut>(
    args: &SyncDeletesArgs,
    orca_db_label: String,
    orca_ids: &HashSet<String>,
    extra_busy_sessions: &HashSet<String>,
    trigger: DeleteTrigger,
    deleter: F,
) -> Result<SyncDeletesReport, String>
where
    F: FnMut(String, String) -> Fut,
    Fut: Future<Output = Result<DeleteConversationOutcome, String>>,
{
    let _run_lock = if !args.dry_run {
        let lock_path = args.data_dir.join(SYNC_DELETES_RUN_LOCK_FILE);
        let lock = tokio::task::spawn_blocking(move || {
            FileLock::acquire(lock_path, Duration::from_secs(5))
        })
        .await
        .map_err(|e| format!("Sync-deletes lock task join error: {}", e))??;
        Some(lock)
    } else {
        None
    };

    let (store, sessions, plan, report) =
        prepare_sync_deletes_plan(args, orca_db_label, orca_ids, extra_busy_sessions)?;

    if args.dry_run || plan.aborted_reason.is_some() || plan.candidates.is_empty() {
        return Ok(report);
    }

    Ok(apply_sync_deletes_candidates(
        &store,
        &args.data_dir,
        &sessions,
        &plan,
        report,
        trigger,
        deleter,
    )
    .await)
}

fn prepare_sync_deletes_plan(
    args: &SyncDeletesArgs,
    orca_db_label: String,
    orca_ids: &HashSet<String>,
    extra_busy_sessions: &HashSet<String>,
) -> Result<(SessionStore, Vec<SessionRecord>, SyncDeletesPlan, SyncDeletesReport), String> {
    let store = SessionStore::new(&args.data_dir)?;
    let sessions = store.list_all()?;
    let tab_store = ManagedTabStore::new(&args.data_dir);
    let mut busy_sessions: HashSet<String> = tab_store
        .list()
        .into_iter()
        .filter(|t| t.busy)
        .map(|t| t.session_id)
        .collect();
    for sid in extra_busy_sessions {
        busy_sessions.insert(sid.clone());
    }

    let now = now_secs();
    let plan = plan_sync_deletes(&sessions, orca_ids, &busy_sessions, now, args.grace_secs);

    let mut confirmed_present_marked = 0usize;
    if !args.dry_run {
        for sid in &plan.confirm_present_session_ids {
            if let Ok(true) = store.mark_orca_confirmed_present(sid) {
                confirmed_present_marked += 1;
            }
        }
    }

    let report = SyncDeletesReport {
        dry_run: args.dry_run,
        orca_db_path: orca_db_label,
        orca_session_count: orca_ids.len(),
        total_local_sessions: sessions.len(),
        confirmed_present_marked,
        candidates: plan.candidates.clone(),
        deleted: Vec::new(),
        failed: Vec::new(),
        skipped_no_orca_id: plan.skipped_no_orca_id,
        skipped_no_conversation_url: plan.skipped_no_conversation_url,
        skipped_still_in_orca: plan.skipped_still_in_orca,
        skipped_busy: plan.skipped_busy,
        skipped_within_grace: plan.skipped_within_grace,
        skipped_unconfirmed_present: plan.skipped_unconfirmed_present,
        skipped_shared_chat_id: plan.skipped_shared_chat_id,
        next_grace_retry_secs: plan.next_grace_retry_secs,
        aborted_reason: plan.aborted_reason.clone(),
    };

    Ok((store, sessions, plan, report))
}

async fn apply_sync_deletes_candidates<F, Fut>(
    store: &SessionStore,
    data_dir: &Path,
    sessions: &[SessionRecord],
    plan: &SyncDeletesPlan,
    mut report: SyncDeletesReport,
    trigger: DeleteTrigger,
    mut deleter: F,
) -> SyncDeletesReport
where
    F: FnMut(String, String) -> Fut,
    Fut: Future<Output = Result<DeleteConversationOutcome, String>>,
{
    let title_previews: HashMap<&str, Option<String>> = sessions
        .iter()
        .map(|rec| (rec.session_id.as_str(), extract_title_preview(rec)))
        .collect();
    let audit_logger = DeleteAuditLogger::new(data_dir);

    for cand in &plan.candidates {
        let title_preview = title_previews
            .get(cand.session_id.as_str())
            .cloned()
            .flatten();

        match deleter(cand.session_id.clone(), cand.conversation_url.clone()).await {
            Ok(outcome) => {
                let outcome_str = match outcome {
                    DeleteConversationOutcome::Deleted => "deleted",
                    DeleteConversationOutcome::NotFoundInSidebar => "not_found_in_sidebar",
                };
                let mut local_err: Option<String> = None;
                if let Err(e) = store.delete(&cand.session_id) {
                    eprintln!(
                        "[gemini-web-acp] warning: deleted Gemini chat '{}' but failed removing local session '{}': {}",
                        cand.chat_id, cand.session_id, e
                    );
                    local_err = Some(format!("failed removing local session: {}", e));
                }
                let record = DeleteAuditRecord::new_delete(
                    now_secs(),
                    trigger,
                    outcome_str,
                    cand.session_id.clone(),
                    Some(cand.orca_session_id.clone()),
                    Some(cand.chat_id.clone()),
                    Some(cand.conversation_url.clone()),
                    title_preview,
                    local_err,
                );
                audit_logger.append_record(&record);

                report.deleted.push(DeletedSessionEntry {
                    session_id: cand.session_id.clone(),
                    orca_session_id: cand.orca_session_id.clone(),
                    conversation_url: cand.conversation_url.clone(),
                    chat_id: cand.chat_id.clone(),
                    outcome: outcome_str.to_string(),
                });
            }
            Err(err_msg) => {
                let record = DeleteAuditRecord::new_delete(
                    now_secs(),
                    trigger,
                    "failed",
                    cand.session_id.clone(),
                    Some(cand.orca_session_id.clone()),
                    Some(cand.chat_id.clone()),
                    Some(cand.conversation_url.clone()),
                    title_preview,
                    Some(err_msg.clone()),
                );
                audit_logger.append_record(&record);

                report.failed.push(FailedDeleteEntry {
                    session_id: cand.session_id.clone(),
                    orca_session_id: cand.orca_session_id.clone(),
                    conversation_url: cand.conversation_url.clone(),
                    chat_id: cand.chat_id.clone(),
                    error: err_msg,
                });
            }
        }
    }

    if !report.deleted.is_empty() || !report.failed.is_empty() {
        let summary = DeleteAuditRecord::new_sync_run(
            now_secs(),
            trigger,
            report.candidates.len(),
            report.deleted.len(),
            report.failed.len(),
            report.skipped_still_in_orca,
            report.skipped_busy,
            report.skipped_within_grace,
            report.skipped_unconfirmed_present,
            report.skipped_shared_chat_id,
            report.skipped_no_orca_id,
            report.skipped_no_conversation_url,
        );
        audit_logger.append_record(&summary);
    }

    report
}

pub async fn run_sync_deletes_cli(args: &SyncDeletesArgs) -> Result<(), String> {
    if args.history {
        let rendered = format_audit_history(&args.data_dir, args.limit, args.json)?;
        println!("{}", rendered);
        return Ok(());
    }

    let report = execute_sync_deletes_with_trigger(
        args,
        &HashSet::new(),
        DeleteTrigger::CliSyncDeletes,
    )
    .await?;
    if args.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("Failed to serialize sync-deletes report: {}", e))?;
        println!("{}", json);
        return Ok(());
    }

    println!("gemini-web-acp sync-deletes");
    println!("===========================");
    println!("Mode            : {}", if report.dry_run { "DRY RUN" } else { "LIVE" });
    println!("Orca DB         : {}", report.orca_db_path);
    println!("Orca sessions   : {}", report.orca_session_count);
    println!("Local sessions  : {}", report.total_local_sessions);
    println!("Candidates      : {}", report.candidates.len());
    println!(
        "Skipped         : no_orca_id={}, no_url={}, still_in_orca={}, busy={}, grace={}, unconfirmed={}, shared_chat={}",
        report.skipped_no_orca_id,
        report.skipped_no_conversation_url,
        report.skipped_still_in_orca,
        report.skipped_busy,
        report.skipped_within_grace,
        report.skipped_unconfirmed_present,
        report.skipped_shared_chat_id
    );
    if let Some(reason) = &report.aborted_reason {
        println!("Aborted         : {}", reason);
        return Ok(());
    }
    if report.dry_run {
        for c in &report.candidates {
            println!(
                "  [dry-run] would delete chat {} (session={}, orca={})",
                c.chat_id, c.session_id, c.orca_session_id
            );
        }
    } else {
        println!("Deleted         : {}", report.deleted.len());
        for d in &report.deleted {
            println!(
                "  [{}] chat {} (session={}, orca={})",
                d.outcome, d.chat_id, d.session_id, d.orca_session_id
            );
        }
        if !report.failed.is_empty() {
            println!("Failed          : {}", report.failed.len());
            for f in &report.failed {
                println!(
                    "  [error] chat {} (session={}): {}",
                    f.chat_id, f.session_id, f.error
                );
            }
        }
    }
    Ok(())
}

/// Parse `GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS` from the process environment (if set and valid).
pub fn env_sync_delete_grace_secs() -> Option<u64> {
    std::env::var("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// Resolve effective grace seconds for background ACP delete reconciliation
/// (`GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS` > `config.json` > default `15`).
pub fn resolve_background_sync_delete_grace_secs(data_dir: &Path) -> u64 {
    resolve_sync_delete_grace_secs(None, env_sync_delete_grace_secs(), data_dir)
}

/// Rate-limited background reconciliation hook called opportunistically during ACP runs.
/// Acquires a short cross-process lock, checks `sync-deletes.state.json` (at most once per
/// `min_interval_secs`), updates the timestamp, and runs reconciliation without blocking prompts
/// and without ever launching Chrome.
pub async fn maybe_run_background_sync_deletes(
    cdp_url: String,
    selectors_path: Option<PathBuf>,
    data_dir: PathBuf,
    min_interval_secs: u64,
    extra_busy_sessions: HashSet<String>,
) {
    let data_dir_for_gate = data_dir.clone();
    let should_run = tokio::task::spawn_blocking(move || {
        try_claim_sync_slot(&data_dir_for_gate, now_secs(), min_interval_secs)
    })
    .await
    .unwrap_or(false);

    if !should_run {
        return;
    }

    let grace_secs = resolve_background_sync_delete_grace_secs(&data_dir);
    let args = SyncDeletesArgs {
        cdp_url,
        selectors_path,
        data_dir,
        orca_db_path: None,
        dry_run: false,
        json: false,
        grace_secs,
        history: false,
        limit: DEFAULT_HISTORY_LIMIT,
    };

    match execute_sync_deletes_with_trigger_and_lock_timeout(
        &args,
        &extra_busy_sessions,
        DeleteTrigger::AutoSyncDeletes,
        Duration::from_millis(250),
    )
    .await
    {
        Ok(report) => {
            if !report.deleted.is_empty() || !report.failed.is_empty() {
                eprintln!(
                    "[gemini-web-acp] background sync-deletes: deleted={}, failed={}, confirmed={}",
                    report.deleted.len(),
                    report.failed.len(),
                    report.confirmed_present_marked
                );
            }
        }
        Err(e) => {
            eprintln!(
                "[gemini-web-acp] background sync-deletes skipped/failed (fail-closed): {}",
                e
            );
        }
    }
}

/// Atomically check and claim the rate-limit slot in `<data_dir>/sync-deletes.state.json`.
/// Returns `true` if `now - last_run_secs >= min_interval_secs` and updates `last_run_secs = now`.
pub fn try_claim_sync_slot(data_dir: &Path, now: u64, min_interval_secs: u64) -> bool {
    if std::fs::create_dir_all(data_dir).is_err() {
        return false;
    }
    let lock_path = data_dir.join("sync-deletes.lock");
    let Ok(_lock) = FileLock::acquire(lock_path, Duration::from_millis(250)) else {
        return false;
    };
    let state_path = data_dir.join("sync-deletes.state.json");
    let mut state: SyncDeletesState = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    if state.last_run_secs > 0 && now.saturating_sub(state.last_run_secs) < min_interval_secs {
        return false;
    }

    state.last_run_secs = now;
    if let Ok(json) = serde_json::to_string_pretty(&state) {
        let tmp = data_dir.join(format!("sync-deletes.{}.tmp", Uuid::new_v4()));
        if std::fs::write(&tmp, json).is_ok() {
            let _ = atomic_replace_file(&tmp, &state_path);
        }
    }
    true
}

