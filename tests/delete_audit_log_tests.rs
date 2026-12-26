use gemini_web_acp::acp::execute_acp_session_delete_with_deleter;
use gemini_web_acp::cli::{parse_args, Command, SyncDeletesArgs};
use gemini_web_acp::config::{ModelChoice, SessionMode};
use gemini_web_acp::delete_audit::{
    audit_log_path, audit_log_rotated_path, extract_title_preview, format_unix_secs_rfc3339,
    read_audit_history, sanitize_title_preview, DeleteAuditLogger, DeleteAuditRecord,
    DeleteTrigger, DEFAULT_HISTORY_LIMIT, TITLE_PREVIEW_MAX_CHARS,
};
use gemini_web_acp::gemini_web::DeleteConversationOutcome;
use gemini_web_acp::session::{SessionRecord, SessionStore, TurnRecord};
use gemini_web_acp::sync_deletes::execute_sync_deletes_with_deleter;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::sync::Mutex;

fn make_session(
    session_id: &str,
    orca_session_id: Option<&str>,
    conversation_url: Option<&str>,
    first_user_msg: Option<&str>,
    created_at_secs: u64,
    updated_at_secs: u64,
    orca_confirmed_present: bool,
) -> SessionRecord {
    let history = first_user_msg
        .map(|u| {
            vec![TurnRecord {
                user: u.to_string(),
                thoughts: vec![],
                assistant: "ok".to_string(),
                timestamp_secs: updated_at_secs,
            }]
        })
        .unwrap_or_default();
    SessionRecord {
        session_id: session_id.to_string(),
        cwd: "D:\\repo".to_string(),
        model: ModelChoice::Neon,
        session_mode: SessionMode::Task,
        conversation_url: conversation_url.map(str::to_string),
        orca_session_id: orca_session_id.map(str::to_string),
        orca_confirmed_present,
        context_injected: false,
        context_deferred: false,
        history,
        created_at_secs,
        updated_at_secs,
    }
}

fn make_sync_args(data_dir: PathBuf, dry_run: bool, grace_secs: u64) -> SyncDeletesArgs {
    SyncDeletesArgs {
        cdp_url: "http://127.0.0.1:9222".to_string(),
        selectors_path: None,
        data_dir,
        orca_db_path: None,
        dry_run,
        json: false,
        grace_secs,
        history: false,
        limit: DEFAULT_HISTORY_LIMIT,
    }
}

#[test]
fn rfc3339_formatting_handles_epoch_leap_days_and_target_dates() {
    assert_eq!(format_unix_secs_rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_unix_secs_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    assert_eq!(
        format_unix_secs_rfc3339(1_709_251_199),
        "2024-02-29T23:59:59Z"
    );
    assert_eq!(
        format_unix_secs_rfc3339(1_798_250_712),
        "2026-12-26T02:05:12Z"
    );
    assert_eq!(
        format_unix_secs_rfc3339(4_107_542_400),
        "2100-03-01T00:00:00Z"
    );
}

#[test]
fn title_preview_cleans_newlines_and_truncates_utf8_safely() {
    let empty = make_session("s1", None, None, None, 100, 100, false);
    assert_eq!(extract_title_preview(&empty), None);

    assert_eq!(sanitize_title_preview("   \r\n\t  "), None);
    assert_eq!(
        sanitize_title_preview("Line 1\r\n  Line 2\t\tLine 3"),
        Some("Line 1 Line 2 Line 3".to_string())
    );

    // Exactly 60 ASCII characters -> kept intact without ellipsis
    let exact60 = "a".repeat(TITLE_PREVIEW_MAX_CHARS);
    assert_eq!(sanitize_title_preview(&exact60), Some(exact60));

    // > 60 multi-byte Chinese characters + newlines -> <= 60 chars, single line, ends with ellipsis
    let long_cn = format!("{}\n{}", "中".repeat(45), "文".repeat(30));
    let preview = sanitize_title_preview(&long_cn).expect("preview");
    assert!(!preview.contains('\n'));
    assert!(!preview.contains('\r'));
    assert_eq!(preview.chars().count(), TITLE_PREVIEW_MAX_CHARS);
    assert!(preview.ends_with('…'));
}

#[test]
fn cli_parses_sync_deletes_history_and_limit_flags() {
    let cmd = parse_args([
        "gemini-web-acp",
        "sync-deletes",
        "--history",
        "--limit",
        "12",
        "--json",
    ])
    .expect("parse --history");
    match cmd {
        Command::SyncDeletes(args) => {
            assert!(args.history);
            assert_eq!(args.limit, 12);
            assert!(args.json);
            assert!(!args.dry_run);
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let cmd_eq = parse_args(["gemini-web-acp", "sync-deletes", "--history", "--limit=7"])
        .expect("parse --limit=7");
    match cmd_eq {
        Command::SyncDeletes(args) => {
            assert!(args.history);
            assert_eq!(args.limit, 7);
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let cmd_default =
        parse_args(["gemini-web-acp", "sync-deletes", "--history"]).expect("parse default limit");
    match cmd_default {
        Command::SyncDeletes(args) => {
            assert!(args.history);
            assert_eq!(args.limit, DEFAULT_HISTORY_LIMIT);
        }
        other => panic!("unexpected command: {:?}", other),
    }

    assert!(parse_args(["gemini-web-acp", "sync-deletes", "--history", "--limit", "0"]).is_err());
    assert!(
        parse_args(["gemini-web-acp", "sync-deletes", "--history", "--limit=abc"]).is_err()
    );
}

#[tokio::test]
async fn acp_session_delete_writes_deleted_not_found_local_only_and_failed_audit_records() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(SessionStore::new(dir.path()).unwrap()));

    let s_deleted = make_session(
        "acp-del-1",
        Some("orca-acp-1"),
        Some("https://gemini.google.com/app/chat_acp_del_1"),
        Some("First line\nSecond line for acp delete"),
        1000,
        1005,
        true,
    );
    let s_not_found = make_session(
        "acp-nf-2",
        Some("orca-acp-2"),
        Some("https://gemini.google.com/app/chat_acp_nf_2"),
        None,
        1000,
        1005,
        true,
    );
    let s_failed = make_session(
        "acp-fail-3",
        Some("orca-acp-3"),
        Some("https://gemini.google.com/app/chat_acp_fail_3"),
        Some("Retry me later"),
        1000,
        1005,
        false,
    );
    let s_local_only = make_session(
        "acp-local-4",
        Some("orca-acp-4"),
        None,
        Some("Local draft"),
        1000,
        1005,
        false,
    );

    {
        let s = store.lock().await;
        s.save(&s_deleted).unwrap();
        s.save(&s_not_found).unwrap();
        s.save(&s_failed).unwrap();
        s.save(&s_local_only).unwrap();
    }

    // 1. Deleted
    execute_acp_session_delete_with_deleter(
        &store,
        dir.path(),
        "acp-del-1",
        false,
        |_sid, _url| async { Ok(DeleteConversationOutcome::Deleted) },
        |_sid, _cid| async {},
    )
    .await;

    // 2. Not found in sidebar
    execute_acp_session_delete_with_deleter(
        &store,
        dir.path(),
        "acp-nf-2",
        false,
        |_sid, _url| async { Ok(DeleteConversationOutcome::NotFoundInSidebar) },
        |_sid, _cid| async {},
    )
    .await;

    // 3. Failed remote delete (preserves local mapping & promotes orca_confirmed_present)
    execute_acp_session_delete_with_deleter(
        &store,
        dir.path(),
        "acp-fail-3",
        false,
        |_sid, _url| async { Err("CDP connection refused".to_string()) },
        |_sid, _cid| async {},
    )
    .await;

    // 4. Local-only (no conversation_url)
    execute_acp_session_delete_with_deleter(
        &store,
        dir.path(),
        "acp-local-4",
        false,
        |_sid, _url| async { panic!("should not invoke remote deleter for local-only session") },
        |_sid, _cid| async {},
    )
    .await;

    // 5. Idempotent delete of already-deleted session -> MUST NOT spam audit log
    execute_acp_session_delete_with_deleter(
        &store,
        dir.path(),
        "acp-del-1",
        false,
        |_sid, _url| async { panic!("should not invoke remote deleter for missing session") },
        |_sid, _cid| async {},
    )
    .await;

    // Check store state
    {
        let s = store.lock().await;
        assert!(s.load("acp-del-1").unwrap().is_none());
        assert!(s.load("acp-nf-2").unwrap().is_none());
        assert!(s.load("acp-local-4").unwrap().is_none());
        let preserved = s.load("acp-fail-3").unwrap().expect("preserved for retry");
        assert!(preserved.orca_confirmed_present);
    }

    // Validate raw NDJSON & typed deserialization
    let raw = std::fs::read_to_string(audit_log_path(dir.path())).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 4, "expected 4 audit lines, got:\n{}", raw);

    // Check raw JSON keys on line 0 and line 1 (null title_preview / error)
    let v0: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v0["event"], "delete");
    assert_eq!(v0["trigger"], "acp_session_delete");
    assert_eq!(v0["outcome"], "deleted");
    assert_eq!(v0["session_id"], "acp-del-1");
    assert_eq!(v0["orca_session_id"], "orca-acp-1");
    assert_eq!(v0["gemini_chat_id"], "chat_acp_del_1");
    assert_eq!(
        v0["conversation_url"],
        "https://gemini.google.com/app/chat_acp_del_1"
    );
    assert_eq!(v0["title_preview"], "First line Second line for acp delete");
    assert!(v0["error"].is_null());
    assert!(v0["timestamp_secs"].as_u64().unwrap() > 0);
    assert!(v0["timestamp_iso"].as_str().unwrap().ends_with('Z'));

    let v1: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(v1["outcome"], "not_found_in_sidebar");
    assert!(v1["title_preview"].is_null());
    assert!(v1["error"].is_null());

    let page = read_audit_history(dir.path(), 10).unwrap();
    assert_eq!(page.total_records, 4);
    match &page.records[2] {
        DeleteAuditRecord::Delete {
            trigger,
            outcome,
            session_id,
            error,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::AcpSessionDelete);
            assert_eq!(outcome, "failed");
            assert_eq!(session_id, "acp-fail-3");
            assert_eq!(error.as_deref(), Some("CDP connection refused"));
        }
        other => panic!("unexpected record: {:?}", other),
    }
    match &page.records[3] {
        DeleteAuditRecord::Delete {
            trigger,
            outcome,
            session_id,
            gemini_chat_id,
            conversation_url,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::AcpSessionDelete);
            assert_eq!(outcome, "local_only");
            assert_eq!(session_id, "acp-local-4");
            assert_eq!(*gemini_chat_id, None);
            assert_eq!(*conversation_url, None);
        }
        other => panic!("unexpected record: {:?}", other),
    }
}

#[tokio::test]
async fn sync_deletes_writes_delete_and_sync_run_records_for_cli_and_auto_triggers() {
    let dir = tempdir().unwrap();
    let store = SessionStore::new(dir.path()).unwrap();

    // Seed 5 sessions:
    // - 1 still in Orca (skipped_still_in_orca = 1)
    // - 1 within grace period (skipped_within_grace = 1)
    // - 3 eligible candidates: deleted, not_found_in_sidebar, failed
    let now = gemini_web_acp::session::now_secs();
    let old = now.saturating_sub(1000);
    store
        .save(&make_session(
            "s-alive",
            Some("orca-alive"),
            Some("https://gemini.google.com/app/chat_alive"),
            Some("Still alive"),
            old,
            old,
            true,
        ))
        .unwrap();
    store
        .save(&make_session(
            "s-grace",
            Some("orca-gone-grace"),
            Some("https://gemini.google.com/app/chat_grace"),
            Some("Too young"),
            now,
            now,
            true,
        ))
        .unwrap();
    store
        .save(&make_session(
            "s-ok",
            Some("orca-gone-ok"),
            Some("https://gemini.google.com/app/chat_ok"),
            Some("Delete me\nwith newline"),
            old,
            old,
            true,
        ))
        .unwrap();
    store
        .save(&make_session(
            "s-nf",
            Some("orca-gone-nf"),
            Some("https://gemini.google.com/app/chat_nf"),
            None,
            old,
            old,
            true,
        ))
        .unwrap();
    store
        .save(&make_session(
            "s-err",
            Some("orca-gone-err"),
            Some("https://gemini.google.com/app/chat_err"),
            Some("Fail me"),
            old,
            old,
            true,
        ))
        .unwrap();

    let orca_ids: HashSet<String> = ["orca-alive".to_string()].into_iter().collect();
    let busy: HashSet<String> = HashSet::new();
    let args = make_sync_args(dir.path().to_path_buf(), false, 300);

    // Run 1: cli_sync_deletes
    let report = execute_sync_deletes_with_deleter(
        &args,
        "fake-orca.db".to_string(),
        &orca_ids,
        &busy,
        DeleteTrigger::CliSyncDeletes,
        |sid, _url| async move {
            match sid.as_str() {
                "s-ok" => Ok(DeleteConversationOutcome::Deleted),
                "s-nf" => Ok(DeleteConversationOutcome::NotFoundInSidebar),
                "s-err" => Err("sidebar timeout".to_string()),
                other => panic!("unexpected candidate {}", other),
            }
        },
    )
    .await
    .expect("cli sync deletes");

    assert_eq!(report.candidates.len(), 3);
    assert_eq!(report.deleted.len(), 2);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.skipped_still_in_orca, 1);
    assert_eq!(report.skipped_within_grace, 1);

    let page1 = read_audit_history(dir.path(), 20).unwrap();
    assert_eq!(page1.total_records, 4, "3 delete + 1 sync_run");

    let mut seen_delete_sids = HashSet::new();
    for rec in &page1.records[..3] {
        match rec {
            DeleteAuditRecord::Delete {
                trigger,
                outcome,
                session_id,
                title_preview,
                error,
                ..
            } => {
                assert_eq!(*trigger, DeleteTrigger::CliSyncDeletes);
                seen_delete_sids.insert(session_id.as_str());
                match session_id.as_str() {
                    "s-ok" => {
                        assert_eq!(outcome, "deleted");
                        assert_eq!(title_preview.as_deref(), Some("Delete me with newline"));
                        assert_eq!(*error, None);
                    }
                    "s-nf" => {
                        assert_eq!(outcome, "not_found_in_sidebar");
                        assert_eq!(*title_preview, None);
                        assert_eq!(*error, None);
                    }
                    "s-err" => {
                        assert_eq!(outcome, "failed");
                        assert_eq!(title_preview.as_deref(), Some("Fail me"));
                        assert_eq!(error.as_deref(), Some("sidebar timeout"));
                    }
                    other => panic!("unexpected sid {}", other),
                }
            }
            other => panic!("expected delete record, got {:?}", other),
        }
    }
    assert_eq!(seen_delete_sids.len(), 3);

    match &page1.records[3] {
        DeleteAuditRecord::SyncRun {
            trigger,
            candidates,
            deleted_count,
            failed_count,
            skipped_still_in_orca,
            skipped_within_grace,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::CliSyncDeletes);
            assert_eq!(*candidates, 3);
            assert_eq!(*deleted_count, 2);
            assert_eq!(*failed_count, 1);
            assert_eq!(*skipped_still_in_orca, 1);
            assert_eq!(*skipped_within_grace, 1);
        }
        other => panic!("expected sync_run record, got {:?}", other),
    }

    // Run 2: auto_sync_deletes retries remaining s-err and succeeds
    let report2 = execute_sync_deletes_with_deleter(
        &args,
        "fake-orca.db".to_string(),
        &orca_ids,
        &busy,
        DeleteTrigger::AutoSyncDeletes,
        |sid, _url| async move {
            assert_eq!(sid, "s-err");
            Ok(DeleteConversationOutcome::Deleted)
        },
    )
    .await
    .expect("auto sync deletes");
    assert_eq!(report2.deleted.len(), 1);
    assert_eq!(report2.failed.len(), 0);

    let page2 = read_audit_history(dir.path(), 20).unwrap();
    assert_eq!(page2.total_records, 6, "4 previous + 1 delete + 1 sync_run");
    match &page2.records[4] {
        DeleteAuditRecord::Delete {
            trigger,
            outcome,
            session_id,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::AutoSyncDeletes);
            assert_eq!(outcome, "deleted");
            assert_eq!(session_id, "s-err");
        }
        other => panic!("unexpected record: {:?}", other),
    }
    match &page2.records[5] {
        DeleteAuditRecord::SyncRun {
            trigger,
            candidates,
            deleted_count,
            failed_count,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::AutoSyncDeletes);
            assert_eq!(*candidates, 1);
            assert_eq!(*deleted_count, 1);
            assert_eq!(*failed_count, 0);
        }
        other => panic!("unexpected record: {:?}", other),
    }
}

#[tokio::test]
async fn dry_run_and_zero_candidate_runs_do_not_write_audit_log() {
    let dir = tempdir().unwrap();
    let store = SessionStore::new(dir.path()).unwrap();
    let now = gemini_web_acp::session::now_secs();
    let old = now.saturating_sub(1000);

    store
        .save(&make_session(
            "s-eligible",
            Some("orca-gone"),
            Some("https://gemini.google.com/app/chat_dry"),
            Some("Dry run session"),
            old,
            old,
            true,
        ))
        .unwrap();

    let orca_ids: HashSet<String> = ["orca-other".to_string()].into_iter().collect();
    let busy: HashSet<String> = HashSet::new();

    // 1. --dry-run with 1 eligible candidate -> MUST NOT create audit log
    let dry_args = make_sync_args(dir.path().to_path_buf(), true, 300);
    let dry_report = execute_sync_deletes_with_deleter(
        &dry_args,
        "fake-orca.db".to_string(),
        &orca_ids,
        &busy,
        DeleteTrigger::CliSyncDeletes,
        |_sid, _url| async { panic!("deleter must not be called in dry_run") },
    )
    .await
    .unwrap();
    assert_eq!(dry_report.candidates.len(), 1);
    assert!(!audit_log_path(dir.path()).exists());

    // 2. Live auto_sync_deletes with 0 candidates -> MUST NOT create audit log
    let all_alive: HashSet<String> = ["orca-gone".to_string(), "orca-other".to_string()]
        .into_iter()
        .collect();
    let live_args = make_sync_args(dir.path().to_path_buf(), false, 300);
    let empty_report = execute_sync_deletes_with_deleter(
        &live_args,
        "fake-orca.db".to_string(),
        &all_alive,
        &busy,
        DeleteTrigger::AutoSyncDeletes,
        |_sid, _url| async { panic!("deleter must not be called with 0 candidates") },
    )
    .await
    .unwrap();
    assert!(empty_report.candidates.is_empty());
    assert!(!audit_log_path(dir.path()).exists());

    // 3. Fail-closed abort (0 Orca sessions) -> MUST NOT create audit log
    let empty_orca: HashSet<String> = HashSet::new();
    let aborted = execute_sync_deletes_with_deleter(
        &live_args,
        "fake-orca.db".to_string(),
        &empty_orca,
        &busy,
        DeleteTrigger::AutoSyncDeletes,
        |_sid, _url| async { panic!("deleter must not be called when aborted") },
    )
    .await
    .unwrap();
    assert!(aborted.aborted_reason.is_some());
    assert!(!audit_log_path(dir.path()).exists());
}

#[test]
fn audit_log_rotates_and_overwrites_existing_backup_safely_on_windows() {
    let dir = tempdir().unwrap();
    // Each serialized DeleteAuditRecord::Delete is ~230-260 bytes.
    // With max_bytes = 350, the 2nd write triggers first rotation to `.1`,
    // and the 3rd & 4th writes trigger overwrite rotations onto existing `.1`.
    let logger = DeleteAuditLogger::with_max_bytes(dir.path(), 350);

    for i in 1..=5u64 {
        let rec = DeleteAuditRecord::new_delete(
            1_798_250_700 + i,
            DeleteTrigger::AutoSyncDeletes,
            "deleted",
            format!("sess-rot-{}", i),
            Some(format!("orca-rot-{}", i)),
            Some(format!("chat_rot_{}", i)),
            Some(format!("https://gemini.google.com/app/chat_rot_{}", i)),
            Some(format!("Rotation test record #{}", i)),
            None,
        );
        logger
            .try_append_record(&rec)
            .unwrap_or_else(|e| panic!("append #{} failed: {}", i, e));
    }

    let active = audit_log_path(dir.path());
    let rotated = audit_log_rotated_path(dir.path());
    assert!(active.is_file(), "active sync-deletes.jsonl should exist");
    assert!(
        rotated.is_file(),
        "rotated sync-deletes.jsonl.1 should exist"
    );

    let active_lines: Vec<String> = std::fs::read_to_string(&active)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let rotated_lines: Vec<String> = std::fs::read_to_string(&rotated)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();

    assert_eq!(active_lines.len(), 1, "active file holds latest record");
    assert_eq!(rotated_lines.len(), 1, ".1 holds previous generation");

    // Verify record #4 is in .1 (overwriting earlier generations #1..#3) and #5 is in active
    let r4: DeleteAuditRecord = serde_json::from_str(&rotated_lines[0]).unwrap();
    let r5: DeleteAuditRecord = serde_json::from_str(&active_lines[0]).unwrap();
    match r4 {
        DeleteAuditRecord::Delete { session_id, .. } => assert_eq!(session_id, "sess-rot-4"),
        other => panic!("unexpected: {:?}", other),
    }
    match r5 {
        DeleteAuditRecord::Delete { session_id, .. } => assert_eq!(session_id, "sess-rot-5"),
        other => panic!("unexpected: {:?}", other),
    }

    // read_audit_history reads across .1 + active in chronological order
    let page = read_audit_history(dir.path(), 10).unwrap();
    assert_eq!(page.total_records, 2);
    match (&page.records[0], &page.records[1]) {
        (
            DeleteAuditRecord::Delete { session_id: s1, .. },
            DeleteAuditRecord::Delete { session_id: s2, .. },
        ) => {
            assert_eq!(s1, "sess-rot-4");
            assert_eq!(s2, "sess-rot-5");
        }
        other => panic!("unexpected order: {:?}", other),
    }
}

#[test]
fn cli_sync_deletes_history_handles_empty_populated_limit_and_json() {
    let dir = tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");

    // 1. Empty log (text): friendly message, exit 0, strictly read-only (no config.json created)
    let out_empty = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["sync-deletes", "--history", "--data-dir"])
        .arg(dir.path())
        .output()
        .expect("run sync-deletes --history empty");
    assert!(out_empty.status.success());
    let stdout_empty = String::from_utf8_lossy(&out_empty.stdout);
    assert!(
        stdout_empty.contains("暂无删除记录"),
        "expected empty notice, got: {}",
        stdout_empty
    );
    assert!(
        !dir.path().join("config.json").exists(),
        "--history must remain strictly read-only"
    );

    // 2. Empty log (--json): valid empty JSON array `[]`, exit 0
    let out_empty_json = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["sync-deletes", "--history", "--json", "--data-dir"])
        .arg(dir.path())
        .output()
        .expect("run sync-deletes --history --json empty");
    assert!(out_empty_json.status.success());
    let empty_val: Value =
        serde_json::from_slice(&out_empty_json.stdout).expect("valid empty json");
    assert_eq!(empty_val, json!([]));

    // 3. Populate 4 delete records + 1 sync_run record
    let logger = DeleteAuditLogger::new(dir.path());
    for i in 1..=4u64 {
        logger
            .try_append_record(&DeleteAuditRecord::new_delete(
                1_798_250_710 + i,
                DeleteTrigger::CliSyncDeletes,
                if i == 3 { "failed" } else { "deleted" },
                format!("hist-sess-{}", i),
                Some(format!("orca-hist-{}", i)),
                Some(format!("chat_hist_{}", i)),
                Some(format!("https://gemini.google.com/app/chat_hist_{}", i)),
                Some(format!("Preview item {}", i)),
                if i == 3 {
                    Some("mock failure".to_string())
                } else {
                    None
                },
            ))
            .unwrap();
    }
    logger
        .try_append_record(&DeleteAuditRecord::new_sync_run(
            1_798_250_720,
            DeleteTrigger::CliSyncDeletes,
            4,
            3,
            1,
            2,
            0,
            1,
            0,
            0,
            0,
            0,
        ))
        .unwrap();

    // 4. Text output with default limit -> shows all 5
    let out_all = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["sync-deletes", "--history", "--data-dir"])
        .arg(dir.path())
        .output()
        .expect("run sync-deletes --history");
    assert!(out_all.status.success());
    let stdout_all = String::from_utf8_lossy(&out_all.stdout);
    assert!(stdout_all.contains("showing latest 5 of 5"));
    assert!(stdout_all.contains("hist-sess-1"));
    assert!(stdout_all.contains("hist-sess-4"));
    assert!(stdout_all.contains("mock failure"));
    assert!(stdout_all.contains("sync_run"));

    // 5. Truncated with --limit 2 (text) -> only latest 2 (hist-sess-4 + sync_run)
    let out_lim = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["sync-deletes", "--history", "--limit", "2", "--data-dir"])
        .arg(dir.path())
        .output()
        .expect("run sync-deletes --history --limit 2");
    assert!(out_lim.status.success());
    let stdout_lim = String::from_utf8_lossy(&out_lim.stdout);
    assert!(stdout_lim.contains("showing latest 2 of 5"));
    assert!(!stdout_lim.contains("hist-sess-1"));
    assert!(!stdout_lim.contains("hist-sess-3"));
    assert!(stdout_lim.contains("hist-sess-4"));
    assert!(stdout_lim.contains("sync_run"));

    // 6. Truncated with --limit 2 --json -> JSON array with 2 deserializable records
    let out_json = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "sync-deletes",
            "--history",
            "--limit",
            "2",
            "--json",
            "--data-dir",
        ])
        .arg(dir.path())
        .output()
        .expect("run sync-deletes --history --limit 2 --json");
    assert!(out_json.status.success());
    let parsed: Vec<DeleteAuditRecord> =
        serde_json::from_slice(&out_json.stdout).expect("parse history json array");
    assert_eq!(parsed.len(), 2);
    match &parsed[0] {
        DeleteAuditRecord::Delete { session_id, .. } => assert_eq!(session_id, "hist-sess-4"),
        other => panic!("unexpected record[0]: {:?}", other),
    }
    match &parsed[1] {
        DeleteAuditRecord::SyncRun {
            candidates,
            deleted_count,
            failed_count,
            ..
        } => {
            assert_eq!(*candidates, 4);
            assert_eq!(*deleted_count, 3);
            assert_eq!(*failed_count, 1);
        }
        other => panic!("unexpected record[1]: {:?}", other),
    }
}

#[tokio::test]
async fn fail_open_unwritable_audit_log_never_blocks_sync_deletes_or_acp_delete() {
    let dir = tempdir().unwrap();
    // Create a directory at `<data_dir>/sync-deletes.jsonl` so file append fails deterministically
    std::fs::create_dir_all(audit_log_path(dir.path())).unwrap();

    // Direct logger check: try_append_record returns Err, append_record swallows safely
    let logger = DeleteAuditLogger::new(dir.path());
    let sample = DeleteAuditRecord::new_delete(
        1_798_250_712,
        DeleteTrigger::CliSyncDeletes,
        "deleted",
        "s-unwritable",
        None,
        None,
        None,
        None,
        None,
    );
    assert!(logger.try_append_record(&sample).is_err());
    logger.append_record(&sample); // must not panic

    // sync-deletes MUST still complete deletion & remove local session despite unwritable audit log
    let store = SessionStore::new(dir.path()).unwrap();
    let old = gemini_web_acp::session::now_secs().saturating_sub(1000);
    store
        .save(&make_session(
            "s-failopen-sync",
            Some("orca-fo-1"),
            Some("https://gemini.google.com/app/chat_fo_1"),
            Some("Still delete me"),
            old,
            old,
            true,
        ))
        .unwrap();
    let orca_ids: HashSet<String> = ["orca-other".to_string()].into_iter().collect();
    let args = make_sync_args(dir.path().to_path_buf(), false, 300);
    let report = execute_sync_deletes_with_deleter(
        &args,
        "fake-orca.db".to_string(),
        &orca_ids,
        &HashSet::new(),
        DeleteTrigger::AutoSyncDeletes,
        |_sid, _url| async { Ok(DeleteConversationOutcome::Deleted) },
    )
    .await
    .expect("sync-deletes must succeed even if audit log is unwritable");
    assert_eq!(report.deleted.len(), 1);
    assert!(store.load("s-failopen-sync").unwrap().is_none());

    // ACP session/delete subprocess against unreachable CDP MUST still return `{}` cleanly
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    store
        .save(&make_session(
            "s-failopen-acp",
            Some("orca-fo-2"),
            Some("https://gemini.google.com/app/chat_fo_2"),
            Some("ACP failopen"),
            old,
            old,
            false,
        ))
        .unwrap();

    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");
    let mut child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--no-auto-launch",
            "--no-auto-sync-deletes",
            "--cdp-url",
            &format!("http://127.0.0.1:{}", closed_port),
            "--data-dir",
        ])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gemini-web-acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "session/delete", "params": {"sessionId": "s-failopen-acp"}})
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0);
    let resp: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"], json!({}));

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());
}

#[test]
fn acp_subprocess_session_delete_writes_real_audit_record_on_cdp_failure() {
    let dir = tempdir().unwrap();
    let store = SessionStore::new(dir.path()).unwrap();
    let old = gemini_web_acp::session::now_secs().saturating_sub(100);
    store
        .save(&make_session(
            "s-acp-subproc-1",
            Some("orca-subproc-1"),
            Some("https://gemini.google.com/app/chat_subproc_1"),
            Some("Investigate production bug\nwith stack trace"),
            old,
            old,
            false,
        ))
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");
    let mut child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--no-auto-launch",
            "--no-auto-sync-deletes",
            "--cdp-url",
            &format!("http://127.0.0.1:{}", closed_port),
            "--data-dir",
        ])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gemini-web-acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 7, "method": "session/delete", "params": {"sessionId": "s-acp-subproc-1"}})
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0);
    let resp: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(resp["id"], 7);
    assert_eq!(resp["result"], json!({}));

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());

    let page = read_audit_history(dir.path(), 10).unwrap();
    assert_eq!(page.total_records, 1);
    match &page.records[0] {
        DeleteAuditRecord::Delete {
            trigger,
            outcome,
            session_id,
            orca_session_id,
            gemini_chat_id,
            conversation_url,
            title_preview,
            error,
            ..
        } => {
            assert_eq!(*trigger, DeleteTrigger::AcpSessionDelete);
            assert_eq!(outcome, "failed");
            assert_eq!(session_id, "s-acp-subproc-1");
            assert_eq!(orca_session_id.as_deref(), Some("orca-subproc-1"));
            assert_eq!(gemini_chat_id.as_deref(), Some("chat_subproc_1"));
            assert_eq!(
                conversation_url.as_deref(),
                Some("https://gemini.google.com/app/chat_subproc_1")
            );
            assert_eq!(
                title_preview.as_deref(),
                Some("Investigate production bug with stack trace")
            );
            assert!(
                error
                    .as_deref()
                    .unwrap_or("")
                    .contains("Chrome CDP unreachable"),
                "unexpected error: {:?}",
                error
            );
        }
        other => panic!("unexpected record: {:?}", other),
    }
}
