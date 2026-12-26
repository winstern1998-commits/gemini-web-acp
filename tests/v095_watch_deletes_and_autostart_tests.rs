use gemini_web_acp::autostart::{
    autostart_log_path, build_register_task_ps_script, collect_autostart_status,
    decode_utf16_le_with_bom, launcher_ps1_path, launcher_vbs_path, parse_target_exe_from_ps1,
    remove_launcher_scripts, render_launcher_ps1, render_launcher_vbs, write_launcher_scripts,
    AutostartScriptOptions, DEFAULT_AUTOSTART_DELAY_SECS, DEFAULT_AUTOSTART_PORT,
    DEFAULT_AUTOSTART_TASK_NAME,
};
use gemini_web_acp::cli::{
    parse_args, AutostartAction, AutostartStatusArgs, Command, SyncDeletesArgs,
};
use gemini_web_acp::config::{
    resolve_sync_delete_grace_secs, ModelChoice, SessionMode,
};
use gemini_web_acp::delete_audit::{
    audit_log_path, read_audit_history, DeleteAuditRecord, DeleteTrigger, DEFAULT_HISTORY_LIMIT,
};
use gemini_web_acp::gemini_web::DeleteConversationOutcome;
use gemini_web_acp::lock::FileLock;
use gemini_web_acp::session::{now_secs, SessionRecord, SessionStore, TurnRecord};
use gemini_web_acp::sync_deletes::{
    check_orca_session_exists, confirm_session_presence_now, execute_sync_deletes_with_deleter,
    plan_sync_deletes, DEFAULT_SYNC_DELETE_GRACE_SECS,
};
use gemini_web_acp::watch_deletes::{
    compute_grace_followup_delay, is_watch_deletes_running, matches_watched_db_filename,
    run_watch_deletes_loop, watch_deletes_lock_path, DirectoryWatcher, WatchLoopConfig,
    DEFAULT_WATCH_DEBOUNCE_MS, DEFAULT_WATCH_FALLBACK_INTERVAL_SECS,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{mpsc, watch};

fn make_record(
    session_id: &str,
    orca_session_id: Option<&str>,
    conversation_url: Option<&str>,
    created_at_secs: u64,
    updated_at_secs: u64,
    orca_confirmed_present: bool,
) -> SessionRecord {
    SessionRecord {
        session_id: session_id.to_string(),
        cwd: "C:\\workspace\\demo".to_string(),
        model: ModelChoice::Neon,
        session_mode: SessionMode::Task,
        conversation_url: conversation_url.map(|s| s.to_string()),
        orca_session_id: orca_session_id.map(|s| s.to_string()),
        orca_confirmed_present,
        context_injected: false,
        context_deferred: false,
        history: vec![TurnRecord {
            user: "Short lived session test".to_string(),
            thoughts: vec![],
            assistant: "ok".to_string(),
            timestamp_secs: updated_at_secs,
        }],
        created_at_secs,
        updated_at_secs,
    }
}

/// Create a temporary SQLite database mimicking Orca's `agent-session-domain.db` schema.
#[cfg(windows)]
fn create_test_orca_db(db_path: &Path, session_ids: &[&str]) {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_void};

    const SQLITE_OK: c_int = 0;

    type Sqlite3Open = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
    type Sqlite3Exec = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *mut c_void,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int;
    type Sqlite3Close = unsafe extern "C" fn(*mut c_void) -> c_int;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    unsafe {
        let dll = CString::new("winsqlite3.dll").unwrap();
        let hmod = LoadLibraryA(dll.as_ptr());
        assert!(!hmod.is_null(), "winsqlite3.dll must be available on Windows");

        let open: Sqlite3Open = std::mem::transmute(GetProcAddress(
            hmod,
            CString::new("sqlite3_open").unwrap().as_ptr(),
        ));
        let exec: Sqlite3Exec = std::mem::transmute(GetProcAddress(
            hmod,
            CString::new("sqlite3_exec").unwrap().as_ptr(),
        ));
        let close: Sqlite3Close = std::mem::transmute(GetProcAddress(
            hmod,
            CString::new("sqlite3_close").unwrap().as_ptr(),
        ));

        let path_c = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
        let mut db: *mut c_void = std::ptr::null_mut();
        assert_eq!(open(path_c.as_ptr(), &mut db), SQLITE_OK);

        let create_sql = CString::new(
            "CREATE TABLE IF NOT EXISTS agent_session_records (session_id TEXT PRIMARY KEY);",
        )
        .unwrap();
        assert_eq!(
            exec(
                db,
                create_sql.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            SQLITE_OK
        );

        for sid in session_ids {
            let escaped = sid.replace('\'', "''");
            let insert_sql = CString::new(format!(
                "INSERT OR REPLACE INTO agent_session_records (session_id) VALUES ('{}');",
                escaped
            ))
            .unwrap();
            assert_eq!(
                exec(
                    db,
                    insert_sql.as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                SQLITE_OK
            );
        }

        close(db);
        FreeLibrary(hmod);
    }
}

#[cfg(not(windows))]
fn create_test_orca_db(db_path: &Path, session_ids: &[&str]) {
    let mut sql = String::from(
        "CREATE TABLE IF NOT EXISTS agent_session_records (session_id TEXT PRIMARY KEY);\n",
    );
    for sid in session_ids {
        sql.push_str(&format!(
            "INSERT OR REPLACE INTO agent_session_records (session_id) VALUES ('{}');\n",
            sid.replace('\'', "''")
        ));
    }
    let status = StdCommand::new("sqlite3")
        .arg(db_path)
        .arg(sql)
        .status()
        .expect("run sqlite3");
    assert!(status.success());
}

// ---------------------------------------------------------------------------
// Deliverable 1: Instant presence confirmation, 15s grace, & grace introspection
// ---------------------------------------------------------------------------

#[test]
fn default_grace_period_is_15s_with_config_and_cli_override() {
    assert_eq!(DEFAULT_SYNC_DELETE_GRACE_SECS, 15);

    let dir = tempdir().unwrap();
    // 4. Default = 15
    assert_eq!(resolve_sync_delete_grace_secs(None, None, dir.path()), 15);

    // 3. config.json override
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "sync_delete_grace_secs": 42 }"#,
    )
    .unwrap();
    assert_eq!(resolve_sync_delete_grace_secs(None, None, dir.path()), 42);

    // 2. Env override beats config.json
    assert_eq!(
        resolve_sync_delete_grace_secs(None, Some(25), dir.path()),
        25
    );

    // 1. CLI override beats env and config.json
    assert_eq!(
        resolve_sync_delete_grace_secs(Some(0), Some(25), dir.path()),
        0
    );
}

#[test]
fn plan_sync_deletes_computes_min_next_grace_retry_only_for_confirmed_non_shared_sessions() {
    let now = 2000u64;
    let grace = 15u64;
    let orca_ids: HashSet<String> = ["orca-alive".to_string()].into_iter().collect();
    let busy: HashSet<String> = HashSet::new();

    let sessions = vec![
        // Alive session owning chat_shared
        make_record(
            "s-alive",
            Some("orca-alive"),
            Some("https://gemini.google.com/app/chat_shared"),
            1900,
            1900,
            true,
        ),
        // Missing, unconfirmed, inside grace (remaining 2s) -> MUST NOT arm next_grace_retry_secs
        make_record(
            "s-unconf-young",
            Some("orca-gone-unconf"),
            Some("https://gemini.google.com/app/chat_unconf"),
            1987,
            1987,
            false,
        ),
        // Missing, confirmed, shares chat_shared, inside grace (remaining 3s) -> MUST NOT arm
        make_record(
            "s-shared-young",
            Some("orca-gone-shared"),
            Some("https://gemini.google.com/app/chat_shared"),
            1988,
            1988,
            true,
        ),
        // Missing, confirmed, unique chat, remaining 11s
        make_record(
            "s-conf-11",
            Some("orca-gone-11"),
            Some("https://gemini.google.com/app/chat_c11"),
            1996,
            1996,
            true,
        ),
        // Missing, confirmed, unique chat, remaining 6s -> MINIMUM!
        make_record(
            "s-conf-6",
            Some("orca-gone-6"),
            Some("https://gemini.google.com/app/chat_c6"),
            1991,
            1991,
            true,
        ),
        // Missing, confirmed, past 15s grace -> eligible candidate right now
        make_record(
            "s-ready",
            Some("orca-gone-ready"),
            Some("https://gemini.google.com/app/chat_ready"),
            1980,
            1985,
            true,
        ),
    ];

    let plan = plan_sync_deletes(&sessions, &orca_ids, &busy, now, grace);
    assert!(plan.aborted_reason.is_none());
    assert_eq!(plan.skipped_within_grace, 4);
    assert_eq!(plan.next_grace_retry_secs, Some(6));
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].session_id, "s-ready");

    // When only unconfirmed or shared sessions are inside grace, next_grace_retry_secs is None
    let only_protected = vec![sessions[0].clone(), sessions[1].clone(), sessions[2].clone()];
    let plan2 = plan_sync_deletes(&only_protected, &orca_ids, &busy, now, grace);
    assert_eq!(plan2.skipped_within_grace, 2);
    assert_eq!(plan2.next_grace_retry_secs, None);
    assert!(plan2.candidates.is_empty());
}

#[test]
fn check_orca_session_exists_and_instant_confirm_work_with_real_sqlite_db() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain.db");
    create_test_orca_db(&db_path, &["orca-present-1", "orca-present-2"]);

    assert_eq!(
        check_orca_session_exists(&db_path, "orca-present-1").unwrap(),
        true
    );
    assert_eq!(
        check_orca_session_exists(&db_path, "orca-missing").unwrap(),
        false
    );
    // Parameterized binding safely handles SQL metacharacters
    assert_eq!(
        check_orca_session_exists(&db_path, "' OR '1'='1").unwrap(),
        false
    );

    let store = SessionStore::new(dir.path()).unwrap();
    let rec = make_record(
        "sess-instant-1",
        Some("orca-present-1"),
        Some("https://gemini.google.com/app/chat_inst_1"),
        1500,
        1500,
        false,
    );
    store.save(&rec).unwrap();

    // Instant confirmation promotes flag to true WITHOUT artificially advancing updated_at_secs
    assert!(confirm_session_presence_now(
        &store,
        "sess-instant-1",
        "orca-present-1",
        Some(&db_path)
    ));
    let loaded = store.load("sess-instant-1").unwrap().unwrap();
    assert!(loaded.orca_confirmed_present);
    assert_eq!(loaded.updated_at_secs, 1500);

    // Second call returns false (already confirmed)
    assert!(!confirm_session_presence_now(
        &store,
        "sess-instant-1",
        "orca-present-1",
        Some(&db_path)
    ));

    // Fail-open when DB is missing
    let missing_db = dir.path().join("nope.db");
    assert!(!confirm_session_presence_now(
        &store,
        "sess-instant-1",
        "orca-present-1",
        Some(&missing_db)
    ));
}

#[test]
fn acp_prompt_completion_instantly_confirms_orca_presence_and_fails_open() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain.db");
    create_test_orca_db(&db_path, &["orca-live-confirm-1"]);

    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");

    // Case 1: Orca DB contains ORCA_AGENT_SESSION_ID -> promoted to true right after session/prompt
    let mut child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["--acp", "--mock", "--data-dir"])
        .arg(dir.path())
        .env("ORCA_AGENT_SESSION_ID", "orca-live-confirm-1")
        .env("GEMINI_WEB_ACP_ORCA_DB", &db_path)
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gemini-web-acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let send = |stdin: &mut std::process::ChildStdin, val: Value| {
        writeln!(stdin, "{}", val).unwrap();
        stdin.flush().unwrap();
    };
    let read_id = |reader: &mut BufReader<std::process::ChildStdout>, target: i64| -> Value {
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF waiting for id={}", target);
            let msg: Value = serde_json::from_str(line.trim()).unwrap();
            if msg.get("id").and_then(|v| v.as_i64()) == Some(target) {
                return msg;
            }
        }
    };

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let _ = read_id(&mut reader, 1);

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": dir.path().to_string_lossy()}}),
    );
    let sid = read_id(&mut reader, 2)["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let store = SessionStore::new(dir.path()).unwrap();
    assert!(!store.load(&sid).unwrap().unwrap().orca_confirmed_present);

    send(
        &mut stdin,
        json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"session/prompt",
            "params":{
                "sessionId": sid,
                "prompt":[{"type":"text","text":"Hello short lived chat"}]
            }
        }),
    );
    let prompt_res = read_id(&mut reader, 3);
    assert_eq!(prompt_res["result"]["stopReason"], "end_turn");

    // Immediately after end_turn, orca_confirmed_present must already be true!
    let rec_after = store.load(&sid).unwrap().unwrap();
    assert!(rec_after.conversation_url.is_some());
    assert!(
        rec_after.orca_confirmed_present,
        "expected instant confirmation on prompt completion"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Case 2: Missing/unavailable Orca DB -> fail-open (turn still succeeds, flag stays false)
    let dir2 = tempdir().unwrap();
    let missing_db = dir2.path().join("missing-orca.db");
    let mut child2 = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["--acp", "--mock", "--data-dir"])
        .arg(dir2.path())
        .env("ORCA_AGENT_SESSION_ID", "orca-missing-db-1")
        .env("GEMINI_WEB_ACP_ORCA_DB", &missing_db)
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gemini-web-acp fail-open");

    let mut stdin2 = child2.stdin.take().unwrap();
    let mut reader2 = BufReader::new(child2.stdout.take().unwrap());
    send(
        &mut stdin2,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let _ = read_id(&mut reader2, 1);
    send(
        &mut stdin2,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": dir2.path().to_string_lossy()}}),
    );
    let sid2 = read_id(&mut reader2, 2)["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    send(
        &mut stdin2,
        json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"session/prompt",
            "params":{
                "sessionId": sid2,
                "prompt":[{"type":"text","text":"Should fail open"}]
            }
        }),
    );
    let res2 = read_id(&mut reader2, 3);
    assert_eq!(res2["result"]["stopReason"], "end_turn");
    let store2 = SessionStore::new(dir2.path()).unwrap();
    assert!(!store2.load(&sid2).unwrap().unwrap().orca_confirmed_present);
    drop(stdin2);
    assert!(child2.wait().unwrap().success());
}

// ---------------------------------------------------------------------------
// Deliverable 2: Native watch-deletes daemon
// ---------------------------------------------------------------------------

#[test]
fn cli_parses_watch_deletes_flags_and_help() {
    let dir = tempdir().unwrap();
    let cmd = parse_args([
        "gemini-web-acp",
        "watch-deletes",
        "--data-dir",
        &dir.path().to_string_lossy(),
    ])
    .expect("default watch-deletes");
    match cmd {
        Command::WatchDeletes(a) => {
            assert_eq!(a.grace_secs, DEFAULT_SYNC_DELETE_GRACE_SECS);
            assert_eq!(a.debounce_ms, DEFAULT_WATCH_DEBOUNCE_MS);
            assert_eq!(a.fallback_interval_secs, DEFAULT_WATCH_FALLBACK_INTERVAL_SECS);
            assert!(!a.ensure_chrome);
            assert!(!a.background);
        }
        other => panic!("unexpected: {:?}", other),
    }

    let cmd_custom = parse_args([
        "gemini-web-acp",
        "watch-deletes",
        "--grace-secs",
        "20",
        "--debounce-ms",
        "750",
        "--fallback-interval-secs",
        "0",
        "--ensure-chrome",
        "--background",
        "--port",
        "9223",
        "--orca-db",
        "C:\\tmp\\agent-session-domain.db",
    ])
    .expect("custom watch-deletes");
    match cmd_custom {
        Command::WatchDeletes(a) => {
            assert_eq!(a.grace_secs, 20);
            assert_eq!(a.debounce_ms, 750);
            assert_eq!(a.fallback_interval_secs, 0);
            assert!(a.ensure_chrome);
            assert!(a.background);
            assert_eq!(a.cdp_url, "http://127.0.0.1:9223");
            assert_eq!(
                a.orca_db_path.as_deref(),
                Some(Path::new("C:\\tmp\\agent-session-domain.db"))
            );
        }
        other => panic!("unexpected: {:?}", other),
    }

    assert_eq!(
        parse_args(["gemini-web-acp", "watch-deletes", "--help"]).unwrap(),
        Command::Help(Some("watch-deletes".to_string()))
    );
}

#[test]
fn watched_db_filename_filter_matches_sqlite_companions_only() {
    let db = "agent-session-domain.db";
    assert!(matches_watched_db_filename("agent-session-domain.db", db));
    assert!(matches_watched_db_filename("agent-session-domain.db-wal", db));
    assert!(matches_watched_db_filename("agent-session-domain.db-journal", db));
    assert!(matches_watched_db_filename("agent-session-domain.db-shm", db));
    assert!(matches_watched_db_filename("sub\\agent-session-domain.db-wal", db));
    #[cfg(windows)]
    assert!(matches_watched_db_filename("AGENT-SESSION-DOMAIN.DB-WAL", db));

    assert!(!matches_watched_db_filename("other.db", db));
    assert!(!matches_watched_db_filename("agent-session-domain.db.bak", db));
    assert!(!matches_watched_db_filename("sessions.json", db));
    assert!(!matches_watched_db_filename("", db));
    assert_eq!(compute_grace_followup_delay(10), Duration::from_secs(11));
}

#[test]
fn watch_deletes_single_instance_lock_exits_0_when_duplicate() {
    let dir = tempdir().unwrap();
    let lock_path = watch_deletes_lock_path(dir.path());
    assert!(!is_watch_deletes_running(dir.path()));

    let held_lock = FileLock::try_acquire(&lock_path)
        .expect("acquire lock")
        .expect("lock should be free");
    assert!(is_watch_deletes_running(dir.path()));
    // Second in-process try_acquire also sees lock held
    assert!(FileLock::try_acquire(&lock_path).unwrap().is_none());

    let db_path = dir.path().join("agent-session-domain.db");
    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");

    // Foreground duplicate exits 0 cleanly and promptly
    let out = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["watch-deletes", "--data-dir"])
        .arg(dir.path())
        .arg("--orca-db")
        .arg(&db_path)
        .output()
        .expect("run duplicate watch-deletes");
    assert!(out.status.success(), "duplicate must exit 0");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("already running"),
        "expected concise already-running message, got: {}",
        stdout
    );

    // Background duplicate also exits 0 cleanly without spawning
    let out_bg = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["watch-deletes", "--background", "--data-dir"])
        .arg(dir.path())
        .arg("--orca-db")
        .arg(&db_path)
        .output()
        .expect("run duplicate watch-deletes --background");
    assert!(out_bg.status.success(), "duplicate --background must exit 0");
    assert!(String::from_utf8_lossy(&out_bg.stdout).contains("already running"));

    drop(held_lock);
    assert!(!is_watch_deletes_running(dir.path()));
}

#[tokio::test]
async fn directory_watcher_detects_sqlite_wal_writes_and_ignores_unrelated_files() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain.db");
    std::fs::write(&db_path, b"init").unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let watcher = DirectoryWatcher::start(db_path.clone(), tx).expect("start watcher");

    // Give watcher thread a brief moment to register ReadDirectoryChangesW
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Unrelated file change should NOT fire
    std::fs::write(dir.path().join("unrelated.txt"), b"hello").unwrap();
    let unrelated = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
    assert!(unrelated.is_err(), "unrelated file must not trigger watcher");

    // SQLite WAL creation/write MUST fire
    std::fs::write(dir.path().join("agent-session-domain.db-wal"), b"wal-frame-1").unwrap();
    let hit = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
    assert!(hit.is_ok(), "SQLite WAL write must trigger directory watcher");

    drop(watcher);
}

#[tokio::test]
async fn watch_deletes_loop_coalesces_debounce_and_schedules_grace_followup_with_audit_log() {
    // Part A: Debounce coalescing (5 rapid events -> exactly 1 sync pass)
    {
        let (fs_tx, fs_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let loop_task = tokio::spawn(async move {
            run_watch_deletes_loop(
                WatchLoopConfig {
                    debounce: Duration::from_millis(160),
                    fallback_interval: None,
                    run_initial_pass: false,
                },
                fs_rx,
                stop_rx,
                move || {
                    let c = Arc::clone(&calls_clone);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Err("simulated transient error".to_string())
                    }
                },
            )
            .await;
        });

        for _ in 0..5 {
            fs_tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        tokio::time::sleep(Duration::from_millis(320)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "5 rapid FS events must coalesce into a single debounced pass"
        );

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), loop_task)
            .await
            .expect("loop exits promptly")
            .unwrap();
    }

    // Part B: CRITICAL Grace-period follow-up scheduling test + watch_deletes audit log + 0-candidate silence
    {
        let dir = tempdir().unwrap();
        let store = SessionStore::new(dir.path()).unwrap();
        let now = now_secs();

        // Short-lived confirmed session just created (`now`), already deleted from Orca DB!
        store
            .save(&make_record(
                "s-short-lived",
                Some("orca-deleted-fast"),
                Some("https://gemini.google.com/app/chat_short_1"),
                now,
                now,
                true,
            ))
            .unwrap();

        let orca_ids: HashSet<String> = ["orca-other-surviving".to_string()].into_iter().collect();
        let busy: HashSet<String> = HashSet::new();
        let sync_args = SyncDeletesArgs {
            cdp_url: "http://127.0.0.1:9223".to_string(),
            selectors_path: None,
            data_dir: dir.path().to_path_buf(),
            orca_db_path: None,
            dry_run: false,
            json: false,
            grace_secs: 2, // short grace window for fast deterministic test
            history: false,
            limit: DEFAULT_HISTORY_LIMIT,
        };

        let (fs_tx, fs_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        let pass_count = Arc::new(AtomicUsize::new(0));
        let pass_count_clone = Arc::clone(&pass_count);
        let deleted_sids = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let deleted_sids_clone = Arc::clone(&deleted_sids);
        let data_dir_for_check = dir.path().to_path_buf();

        let loop_task = tokio::spawn(async move {
            run_watch_deletes_loop(
                WatchLoopConfig {
                    debounce: Duration::from_millis(80),
                    fallback_interval: None, // Disable fallback to PROVE grace follow-up timer drives cleanup!
                    run_initial_pass: false,
                },
                fs_rx,
                stop_rx,
                move || {
                    let args_c = sync_args.clone();
                    let orca_c = orca_ids.clone();
                    let busy_c = busy.clone();
                    let pc = Arc::clone(&pass_count_clone);
                    let del_c = Arc::clone(&deleted_sids_clone);
                    async move {
                        pc.fetch_add(1, Ordering::SeqCst);
                        execute_sync_deletes_with_deleter(
                            &args_c,
                            "test-orca.db".to_string(),
                            &orca_c,
                            &busy_c,
                            DeleteTrigger::WatchDeletes,
                            move |sid, _url| {
                                let d = Arc::clone(&del_c);
                                async move {
                                    d.lock().await.push(sid);
                                    Ok(DeleteConversationOutcome::Deleted)
                                }
                            },
                        )
                        .await
                    }
                },
            )
            .await;
        });

        // Send ONLY ONE FS event (simulating the user deleting the chat immediately after creation).
        // Never send another FS event!
        fs_tx.send(()).unwrap();

        // Wait for the first debounced pass (should run inside the 2s grace window -> 0 deletions, NO audit log!)
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(pass_count.load(Ordering::SeqCst), 1);
        assert!(deleted_sids.lock().await.is_empty());
        assert!(
            !audit_log_path(&data_dir_for_check).exists(),
            "0-candidate pass during grace window MUST NOT write audit log"
        );

        // Wait for the auto-scheduled grace follow-up timer (remaining + 1s <= 3s) without ANY extra FS event!
        let mut cleaned = false;
        for _ in 0..45 {
            if !deleted_sids.lock().await.is_empty() {
                cleaned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            cleaned,
            "grace follow-up timer must automatically delete short-lived session after grace expires"
        );
        assert_eq!(*deleted_sids.lock().await, vec!["s-short-lived".to_string()]);
        assert_eq!(pass_count.load(Ordering::SeqCst), 2);
        assert!(store.load("s-short-lived").unwrap().is_none());

        // Verify `watch_deletes` audit log entries were written
        let page = read_audit_history(dir.path(), 10).unwrap();
        assert_eq!(page.total_records, 2, "expected 1 delete + 1 sync_run record");
        match &page.records[0] {
            DeleteAuditRecord::Delete {
                trigger,
                outcome,
                session_id,
                ..
            } => {
                assert_eq!(*trigger, DeleteTrigger::WatchDeletes);
                assert_eq!(trigger.as_str(), "watch_deletes");
                assert_eq!(outcome, "deleted");
                assert_eq!(session_id, "s-short-lived");
            }
            other => panic!("expected Delete record, got {:?}", other),
        }
        match &page.records[1] {
            DeleteAuditRecord::SyncRun {
                trigger,
                deleted_count,
                ..
            } => {
                assert_eq!(*trigger, DeleteTrigger::WatchDeletes);
                assert_eq!(*deleted_count, 1);
            }
            other => panic!("expected SyncRun record, got {:?}", other),
        }

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), loop_task)
            .await
            .expect("loop exits cleanly")
            .unwrap();
    }
}

// ---------------------------------------------------------------------------
// Deliverable 3: Self-contained autostart subcommand
// ---------------------------------------------------------------------------

#[test]
fn cli_parses_autostart_subcommands_and_flags() {
    let dir = tempdir().unwrap();

    // Default install
    let cmd = parse_args([
        "gemini-web-acp",
        "autostart",
        "install",
        "--data-dir",
        &dir.path().to_string_lossy(),
    ])
    .expect("autostart install default");
    match cmd {
        Command::Autostart(a) => match a.action {
            AutostartAction::Install(i) => {
                assert_eq!(i.port, DEFAULT_AUTOSTART_PORT);
                assert_eq!(i.delay_secs, DEFAULT_AUTOSTART_DELAY_SECS);
                assert!(!i.no_watch_deletes);
                assert_eq!(i.task_name, DEFAULT_AUTOSTART_TASK_NAME);
                assert_eq!(i.exe_path, None);
            }
            other => panic!("unexpected action: {:?}", other),
        },
        other => panic!("unexpected cmd: {:?}", other),
    }

    // Custom install
    let cmd_custom = parse_args([
        "gemini-web-acp",
        "autostart",
        "install",
        "--port",
        "9225",
        "--delay-secs",
        "12",
        "--no-watch-deletes",
        "--task-name",
        "Custom-Task",
        "--exe-path",
        "D:\\bin\\gemini-web-acp.exe",
    ])
    .expect("autostart install custom");
    match cmd_custom {
        Command::Autostart(a) => match a.action {
            AutostartAction::Install(i) => {
                assert_eq!(i.port, 9225);
                assert_eq!(i.delay_secs, 12);
                assert!(i.no_watch_deletes);
                assert_eq!(i.task_name, "Custom-Task");
                assert_eq!(
                    i.exe_path.as_deref(),
                    Some(Path::new("D:\\bin\\gemini-web-acp.exe"))
                );
            }
            other => panic!("unexpected action: {:?}", other),
        },
        other => panic!("unexpected cmd: {:?}", other),
    }

    // Uninstall
    let cmd_un = parse_args([
        "gemini-web-acp",
        "autostart",
        "uninstall",
        "--task-name",
        "Custom-Task",
    ])
    .expect("autostart uninstall");
    assert!(matches!(
        cmd_un,
        Command::Autostart(ref a) if matches!(a.action, AutostartAction::Uninstall(ref u) if u.task_name == "Custom-Task")
    ));

    // Status --json
    let cmd_st = parse_args([
        "gemini-web-acp",
        "autostart",
        "status",
        "--json",
        "--port",
        "9223",
    ])
    .expect("autostart status");
    assert!(matches!(
        cmd_st,
        Command::Autostart(ref a) if matches!(a.action, AutostartAction::Status(ref s) if s.json && s.port == 9223)
    ));

    // Missing or unknown action -> Err
    assert!(parse_args(["gemini-web-acp", "autostart"]).is_err());
    assert!(parse_args(["gemini-web-acp", "autostart", "bogus"]).is_err());

    // Help
    assert_eq!(
        parse_args(["gemini-web-acp", "autostart", "--help"]).unwrap(),
        Command::Help(Some("autostart".to_string()))
    );
}

#[test]
fn autostart_script_generation_is_self_contained_clean_and_safe() {
    let dir = tempdir().unwrap();
    let fake_exe = PathBuf::from(r"C:\Program Files\GeminiWebAcp\gemini-web-acp.exe");
    let opts = AutostartScriptOptions {
        exe_path: fake_exe.clone(),
        data_dir: dir.path().to_path_buf(),
        port: 9223,
        watch_deletes: true,
    };

    let (vbs_path, ps1_path) = write_launcher_scripts(&opts).expect("write scripts");
    assert_eq!(vbs_path, launcher_vbs_path(dir.path()));
    assert_eq!(ps1_path, launcher_ps1_path(dir.path()));
    assert!(vbs_path.is_file());
    assert!(ps1_path.is_file());

    let vbs_raw = std::fs::read(&vbs_path).unwrap();
    assert!(
        vbs_raw.starts_with(&[0xFF, 0xFE]),
        "autostart-launcher.vbs must be UTF-16 LE with BOM"
    );
    let vbs = decode_utf16_le_with_bom(&vbs_raw).unwrap();
    assert!(vbs.contains("WScript.Shell"));
    assert!(vbs.contains("powershell.exe"));
    assert!(vbs.contains("-WindowStyle Hidden"));
    assert!(vbs.contains("shell.Run cmd, 0, False"));
    assert!(vbs.contains(&ps1_path.to_string_lossy().as_ref()));
    assert!(!vbs.contains("\\\"\"\""), "VBS must not contain malformed backslash quote escape");

    let ps1 = std::fs::read_to_string(&ps1_path).unwrap();
    assert!(ps1.contains(&fake_exe.to_string_lossy().as_ref()));
    assert!(ps1.contains("$Port = 9223"));
    assert!(ps1.contains("$StartWatchDeletes = $true"));
    assert!(ps1.contains("$req.Proxy = $null"), "must bypass system HTTP proxy");
    assert!(ps1.contains("http://127.0.0.1:$TargetPort/json/version"));
    assert!(ps1.contains("launch-chrome"));
    assert!(ps1.contains("--background"));
    assert!(ps1.contains("hide-chrome"));
    assert!(ps1.contains("watch-deletes"));
    assert!(ps1.contains("ProcessStartInfo"));
    assert!(ps1.contains("RedirectStandardInput = $false"));
    assert!(ps1.contains("RedirectStandardOutput = $false"));
    assert!(ps1.contains("RedirectStandardError = $false"));
    assert!(ps1.contains("CreateNoWindow = $true"));
    assert!(ps1.contains("524288"), "must cap/rotate autostart.log at 512 KiB");

    // Verify dynamic rendering with synthetic paths never embeds the current machine's profile path
    let synthetic_ps1 = render_launcher_ps1(&AutostartScriptOptions {
        exe_path: PathBuf::from(r"C:\Apps\gemini-web-acp\gemini-web-acp.exe"),
        data_dir: PathBuf::from(r"C:\ProgramData\gemini-web-acp-synthetic"),
        port: 9223,
        watch_deletes: true,
    });
    assert!(synthetic_ps1.contains(r"C:\Apps\gemini-web-acp\gemini-web-acp.exe"));
    assert!(synthetic_ps1.contains(r"C:\ProgramData\gemini-web-acp-synthetic"));
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            assert!(
                !synthetic_ps1.contains(profile.trim()),
                "rendered script must use only dynamically supplied paths, not host USERPROFILE"
            );
        }
    }

    // Target exe round-trip from ps1 header
    assert_eq!(
        parse_target_exe_from_ps1(&ps1_path).as_deref(),
        Some(r"C:\Program Files\GeminiWebAcp\gemini-web-acp.exe")
    );

    // Toggle --no-watch-deletes
    let ps1_no_watch = render_launcher_ps1(&AutostartScriptOptions {
        watch_deletes: false,
        ..opts.clone()
    });
    assert!(ps1_no_watch.contains("$StartWatchDeletes = $false"));

    // Verify task registration script properties
    let reg_script = build_register_task_ps_script(
        DEFAULT_AUTOSTART_TASK_NAME,
        &vbs_path,
        8,
        9223,
        true,
    );
    assert!(reg_script.contains("wscript.exe"));
    assert!(reg_script.contains("//B //Nologo"));
    assert!(reg_script.contains("-AtLogOn"));
    assert!(reg_script.contains("PT8S"));
    assert!(reg_script.contains("-LogonType Interactive -RunLevel Limited"));
    assert!(reg_script.contains("-AllowStartIfOnBatteries"));
    assert!(reg_script.contains("-DontStopIfGoingOnBatteries"));
    assert!(reg_script.contains("-ExecutionTimeLimit ([TimeSpan]::Zero)"));
    assert!(reg_script.contains("-Force"));
    assert!(reg_script.contains("Orca + gemini-web-acp"));

    // Verify render_launcher_vbs quotes cleanly
    let vbs_direct = render_launcher_vbs(&ps1_path);
    assert_eq!(vbs, vbs_direct);

    // remove_launcher_scripts removes scripts idempotently without touching logs/user data
    std::fs::write(autostart_log_path(dir.path()), "keep me\n").unwrap();
    std::fs::write(dir.path().join("sessions.json"), "{}").unwrap();
    assert_eq!(remove_launcher_scripts(dir.path()).unwrap(), (true, true));
    assert_eq!(remove_launcher_scripts(dir.path()).unwrap(), (false, false));
    assert!(autostart_log_path(dir.path()).is_file());
    assert!(dir.path().join("sessions.json").is_file());
}

#[tokio::test]
async fn autostart_status_reports_live_cdp_and_watch_deletes_lock_in_isolated_temp_dir() {
    let dir = tempdir().unwrap();

    // Start an ephemeral local HTTP server simulating Chrome CDP /json/version
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_thread = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let body = r#"{"Browser":"Chrome/135.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1/devtools/browser/test"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    // Write launcher scripts and hold watch-deletes lock inside isolated temp dir
    let fake_exe = PathBuf::from(r"C:\Tools\gemini-web-acp.exe");
    write_launcher_scripts(&AutostartScriptOptions {
        exe_path: fake_exe,
        data_dir: dir.path().to_path_buf(),
        port,
        watch_deletes: true,
    })
    .unwrap();
    let _watch_lock = FileLock::try_acquire(watch_deletes_lock_path(dir.path()))
        .unwrap()
        .unwrap();

    let status = collect_autostart_status(&AutostartStatusArgs {
        data_dir: dir.path().to_path_buf(),
        task_name: "GeminiWebAcp-Test-NonExistent-Task-99999".to_string(),
        port,
        json: true,
    })
    .await;

    let _ = server_thread.join();

    assert!(!status.task_registered);
    assert!(status.launcher_vbs_exists);
    assert!(status.launcher_ps1_exists);
    assert_eq!(
        status.target_exe_path.as_deref(),
        Some(r"C:\Tools\gemini-web-acp.exe")
    );
    assert!(status.cdp_reachable);
    assert_eq!(status.cdp_browser.as_deref(), Some("Chrome/135.0.0.0"));
    assert!(status.watch_deletes_running);
}
