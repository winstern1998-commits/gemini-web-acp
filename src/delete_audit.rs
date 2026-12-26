use crate::lock::FileLock;
use crate::session::SessionRecord;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Active NDJSON audit log filename under `<data_dir>`.
pub const AUDIT_LOG_FILE_NAME: &str = "sync-deletes.jsonl";
/// Single rotated backup filename under `<data_dir>`.
pub const AUDIT_LOG_ROTATED_FILE_NAME: &str = "sync-deletes.jsonl.1";
/// Dedicated cross-process OS file lock for audit log rotation & append.
pub const AUDIT_LOG_LOCK_FILE_NAME: &str = "sync-deletes-audit.lock";
/// Default rotation threshold: 1 MiB.
pub const DEFAULT_AUDIT_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// Default number of recent records shown by `sync-deletes --history`.
pub const DEFAULT_HISTORY_LIMIT: usize = 20;
/// Maximum character length for `title_preview` extracted from a session's first user message.
pub const TITLE_PREVIEW_MAX_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeleteTrigger {
    AcpSessionDelete,
    AutoSyncDeletes,
    CliSyncDeletes,
    WatchDeletes,
}

impl DeleteTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeleteTrigger::AcpSessionDelete => "acp_session_delete",
            DeleteTrigger::AutoSyncDeletes => "auto_sync_deletes",
            DeleteTrigger::CliSyncDeletes => "cli_sync_deletes",
            DeleteTrigger::WatchDeletes => "watch_deletes",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DeleteAuditRecord {
    Delete {
        timestamp_secs: u64,
        timestamp_iso: String,
        trigger: DeleteTrigger,
        outcome: String,
        session_id: String,
        #[serde(default)]
        orca_session_id: Option<String>,
        #[serde(default)]
        gemini_chat_id: Option<String>,
        #[serde(default)]
        conversation_url: Option<String>,
        #[serde(default)]
        title_preview: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    SyncRun {
        timestamp_secs: u64,
        timestamp_iso: String,
        trigger: DeleteTrigger,
        candidates: usize,
        deleted_count: usize,
        failed_count: usize,
        #[serde(default)]
        skipped_still_in_orca: usize,
        #[serde(default)]
        skipped_busy: usize,
        #[serde(default)]
        skipped_within_grace: usize,
        #[serde(default)]
        skipped_unconfirmed_present: usize,
        #[serde(default)]
        skipped_shared_chat_id: usize,
        #[serde(default)]
        skipped_no_orca_id: usize,
        #[serde(default)]
        skipped_no_conversation_url: usize,
    },
}

impl DeleteAuditRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new_delete(
        timestamp_secs: u64,
        trigger: DeleteTrigger,
        outcome: impl Into<String>,
        session_id: impl Into<String>,
        orca_session_id: Option<String>,
        gemini_chat_id: Option<String>,
        conversation_url: Option<String>,
        title_preview: Option<String>,
        error: Option<String>,
    ) -> Self {
        Self::Delete {
            timestamp_secs,
            timestamp_iso: format_unix_secs_rfc3339(timestamp_secs),
            trigger,
            outcome: outcome.into(),
            session_id: session_id.into(),
            orca_session_id,
            gemini_chat_id,
            conversation_url,
            title_preview,
            error,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_sync_run(
        timestamp_secs: u64,
        trigger: DeleteTrigger,
        candidates: usize,
        deleted_count: usize,
        failed_count: usize,
        skipped_still_in_orca: usize,
        skipped_busy: usize,
        skipped_within_grace: usize,
        skipped_unconfirmed_present: usize,
        skipped_shared_chat_id: usize,
        skipped_no_orca_id: usize,
        skipped_no_conversation_url: usize,
    ) -> Self {
        Self::SyncRun {
            timestamp_secs,
            timestamp_iso: format_unix_secs_rfc3339(timestamp_secs),
            trigger,
            candidates,
            deleted_count,
            failed_count,
            skipped_still_in_orca,
            skipped_busy,
            skipped_within_grace,
            skipped_unconfirmed_present,
            skipped_shared_chat_id,
            skipped_no_orca_id,
            skipped_no_conversation_url,
        }
    }
}

/// Format Unix epoch seconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_unix_secs_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, m, d, hour, minute, second
    )
}

/// Extract a short, single-line title preview (`<= 60` chars) from the first non-empty
/// user message in a `SessionRecord`. Returns `None` if no user message exists.
pub fn extract_title_preview(rec: &SessionRecord) -> Option<String> {
    for turn in &rec.history {
        if let Some(preview) = sanitize_title_preview(&turn.user) {
            return Some(preview);
        }
    }
    None
}

/// Collapse line breaks / whitespace and truncate to at most `TITLE_PREVIEW_MAX_CHARS` chars.
pub fn sanitize_title_preview(raw: &str) -> Option<String> {
    let mut normalized = String::new();
    let mut prev_ws = true;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            normalized.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    let char_count = trimmed.chars().count();
    if char_count <= TITLE_PREVIEW_MAX_CHARS {
        return Some(trimmed.to_string());
    }

    let mut out: String = trimmed
        .chars()
        .take(TITLE_PREVIEW_MAX_CHARS.saturating_sub(1))
        .collect();
    out.push('…');
    Some(out)
}

pub fn audit_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUDIT_LOG_FILE_NAME)
}

pub fn audit_log_rotated_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUDIT_LOG_ROTATED_FILE_NAME)
}

/// Append-only NDJSON audit logger with bounded size rotation (`sync-deletes.jsonl` -> `.1`).
#[derive(Debug, Clone)]
pub struct DeleteAuditLogger {
    data_dir: PathBuf,
    max_bytes: u64,
}

impl DeleteAuditLogger {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            max_bytes: DEFAULT_AUDIT_LOG_MAX_BYTES,
        }
    }

    pub fn with_max_bytes(data_dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self {
            data_dir: data_dir.into(),
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn log_path(&self) -> PathBuf {
        audit_log_path(&self.data_dir)
    }

    pub fn rotated_path(&self) -> PathBuf {
        audit_log_rotated_path(&self.data_dir)
    }

    fn lock_path(&self) -> PathBuf {
        self.data_dir.join(AUDIT_LOG_LOCK_FILE_NAME)
    }

    /// Fail-open append: logs a warning to stderr on any I/O failure and never interrupts callers.
    pub fn append_record(&self, record: &DeleteAuditRecord) {
        if let Err(e) = self.try_append_record(record) {
            eprintln!(
                "[gemini-web-acp] warning: failed to append delete audit log '{}': {}",
                self.log_path().display(),
                e
            );
        }
    }

    /// Fallible append + size-based rotation, serialized by a cross-process file lock.
    pub fn try_append_record(&self, record: &DeleteAuditRecord) -> Result<(), String> {
        let mut line = serde_json::to_string(record)
            .map_err(|e| format!("Failed to serialize delete audit record: {}", e))?;
        line.push('\n');
        let line_len = line.len() as u64;

        fs::create_dir_all(&self.data_dir).map_err(|e| {
            format!(
                "Failed to create audit log directory '{}': {}",
                self.data_dir.display(),
                e
            )
        })?;

        let _lock = FileLock::acquire(self.lock_path(), Duration::from_secs(2))?;

        let log_path = self.log_path();
        let rotated_path = self.rotated_path();

        let existing_len = match fs::metadata(&log_path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(format!(
                        "Audit log path '{}' is not a regular file",
                        log_path.display()
                    ));
                }
                meta.len()
            }
            Err(e) if e.kind() == ErrorKind::NotFound => 0,
            Err(e) => {
                return Err(format!(
                    "Failed to inspect audit log '{}': {}",
                    log_path.display(),
                    e
                ))
            }
        };

        if existing_len > 0
            && (existing_len >= self.max_bytes
                || existing_len.saturating_add(line_len) > self.max_bytes)
        {
            rotate_file_replacing(&log_path, &rotated_path)?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("Failed to open audit log '{}': {}", log_path.display(), e))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| format!("Failed to write audit log '{}': {}", log_path.display(), e))?;

        Ok(())
    }
}

/// Rotate `src` to `dst`, replacing any pre-existing `dst` safely on Windows and Unix.
/// Never removes `src` on failure.
fn rotate_file_replacing(src: &Path, dst: &Path) -> Result<(), String> {
    let mut last_err = None;
    for attempt in 0..8u32 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                last_err = Some(e);
                let _ = fs::remove_file(dst);
            }
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt < 7 => {
                last_err = Some(e);
                if attempt >= 2 && dst.is_file() {
                    let _ = fs::remove_file(dst);
                }
                std::thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    Err(format!(
        "Failed to rotate '{}' to '{}': {}",
        src.display(),
        dst.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditHistoryPage {
    pub total_records: usize,
    pub records: Vec<DeleteAuditRecord>,
    pub log_path: PathBuf,
}

/// Read up to `limit` most recent audit records across `sync-deletes.jsonl.1` (older) and
/// `sync-deletes.jsonl` (newer), returning them in chronological order (oldest -> newest).
pub fn read_audit_history(data_dir: &Path, limit: usize) -> Result<AuditHistoryPage, String> {
    let active_path = audit_log_path(data_dir);
    let rotated_path = audit_log_rotated_path(data_dir);

    let mut all_records = Vec::new();
    for path in [&rotated_path, &active_path] {
        read_ndjson_file(path, &mut all_records)?;
    }

    let total_records = all_records.len();
    let keep = limit.min(total_records);
    let records = all_records.split_off(total_records - keep);

    Ok(AuditHistoryPage {
        total_records,
        records,
        log_path: active_path,
    })
}

fn read_ndjson_file(path: &Path, out: &mut Vec<DeleteAuditRecord>) -> Result<(), String> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "Failed to read audit log '{}': {}",
                path.display(),
                e
            ))
        }
    };

    let reader = BufReader::new(file);
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| {
            format!(
                "Failed to read line {} of '{}': {}",
                idx + 1,
                path.display(),
                e
            )
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<DeleteAuditRecord>(trimmed) {
            Ok(rec) => out.push(rec),
            Err(e) => {
                eprintln!(
                    "[gemini-web-acp] warning: skipping malformed audit log line {} in '{}': {}",
                    idx + 1,
                    path.display(),
                    e
                );
            }
        }
    }
    Ok(())
}

/// Render `sync-deletes --history` output (either JSON array or human-readable lines).
pub fn format_audit_history(data_dir: &Path, limit: usize, json: bool) -> Result<String, String> {
    let page = read_audit_history(data_dir, limit)?;
    if json {
        return serde_json::to_string_pretty(&page.records)
            .map_err(|e| format!("Failed to serialize delete audit history: {}", e));
    }

    if page.records.is_empty() {
        return Ok(format!(
            "暂无删除记录（日志文件: {}）",
            page.log_path.display()
        ));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "gemini-web-acp sync-deletes history (showing latest {} of {} record(s))\n",
        page.records.len(),
        page.total_records
    ));
    out.push_str(&format!("Log file: {}\n", page.log_path.display()));
    out.push_str("--------------------------------------------------------------------------------\n");

    for rec in &page.records {
        match rec {
            DeleteAuditRecord::Delete {
                timestamp_iso,
                trigger,
                outcome,
                session_id,
                orca_session_id,
                gemini_chat_id,
                title_preview,
                error,
                ..
            } => {
                let chat = gemini_chat_id.as_deref().unwrap_or("-");
                let orca = orca_session_id.as_deref().unwrap_or("-");
                out.push_str(&format!(
                    "{} | delete   | {:<18} | {:<20} | chat={} | session={} | orca={}",
                    timestamp_iso,
                    trigger.as_str(),
                    outcome,
                    chat,
                    session_id,
                    orca
                ));
                if let Some(preview) = title_preview.as_deref() {
                    out.push_str(&format!(" | preview={:?}", preview));
                }
                if let Some(err) = error.as_deref() {
                    out.push_str(&format!(" | error={}", err));
                }
                out.push('\n');
            }
            DeleteAuditRecord::SyncRun {
                timestamp_iso,
                trigger,
                candidates,
                deleted_count,
                failed_count,
                skipped_still_in_orca,
                skipped_busy,
                skipped_within_grace,
                skipped_unconfirmed_present,
                skipped_shared_chat_id,
                ..
            } => {
                out.push_str(&format!(
                    "{} | sync_run | {:<18} | candidates={} deleted={} failed={} (skipped: still_in_orca={}, busy={}, grace={}, unconfirmed={}, shared_chat={})\n",
                    timestamp_iso,
                    trigger.as_str(),
                    candidates,
                    deleted_count,
                    failed_count,
                    skipped_still_in_orca,
                    skipped_busy,
                    skipped_within_grace,
                    skipped_unconfirmed_present,
                    skipped_shared_chat_id
                ));
            }
        }
    }

    Ok(out.trim_end_matches('\n').to_string())
}
