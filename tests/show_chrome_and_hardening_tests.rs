use gemini_web_acp::autostart::{
    decode_utf16_le_with_bom, encode_utf16_le_with_bom, render_launcher_ps1,
    write_launcher_scripts, AutostartScriptOptions,
};
use gemini_web_acp::cdp::{CdpClient, CdpTarget};
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{ModelChoice, SessionMode};
use gemini_web_acp::gemini_web::{extract_gemini_chat_id, is_bare_gemini_app_url};
use gemini_web_acp::session::{load_sessions_readonly, SessionRecord, SessionStore};
use gemini_web_acp::sync_deletes::{
    query_orca_session_activity_ms, resolve_background_sync_delete_grace_secs,
};
use gemini_web_acp::tab_pool::{
    plan_extra_bare_app_tabs_to_close, select_reusable_tab_for_session, ManagedTab,
    ManagedTabStore,
};
use gemini_web_acp::window_ctrl::{
    activate_or_open_cdp_tab, activate_or_open_cdp_tab_managed, normalize_cwd_for_match,
    resolve_show_target, resolve_show_target_from_candidates, ResolvedShowTarget,
    ShowChromeTabAction,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

fn make_session(
    session_id: &str,
    orca_session_id: Option<&str>,
    cwd: &str,
    conversation_url: Option<&str>,
    updated_at_secs: u64,
) -> SessionRecord {
    SessionRecord {
        session_id: session_id.to_string(),
        cwd: cwd.to_string(),
        model: ModelChoice::Neon,
        session_mode: SessionMode::Task,
        conversation_url: conversation_url.map(|s| s.to_string()),
        orca_session_id: orca_session_id.map(|s| s.to_string()),
        orca_confirmed_present: true,
        context_injected: false,
        context_deferred: false,
        history: vec![],
        created_at_secs: updated_at_secs.saturating_sub(10),
        updated_at_secs,
    }
}

#[test]
fn cli_parses_show_chrome_extended_flags_and_help() {
    let cmd = parse_args([
        "gemini-web-acp",
        "show-chrome",
        "--session",
        "orca-sess-123",
        "--url",
        "https://gemini.google.com/app/abcdef123456",
        "--cwd",
        r"C:\Workspaces\demo",
        "--port",
        "9223",
        "--json",
    ])
    .expect("parse show-chrome");

    match cmd {
        Command::ShowChrome(a) => {
            assert_eq!(a.session.as_deref(), Some("orca-sess-123"));
            assert_eq!(
                a.url.as_deref(),
                Some("https://gemini.google.com/app/abcdef123456")
            );
            assert_eq!(a.cwd.as_deref(), Some(r"C:\Workspaces\demo"));
            assert_eq!(a.cdp_url, "http://127.0.0.1:9223");
            assert!(a.json);
        }
        other => panic!("expected ShowChrome, got {:?}", other),
    }

    let cmd_eq = parse_args([
        "gemini-web-acp",
        "show-chrome",
        "--session=internal-1",
        "--url=bareChatId99",
        "--cwd=C:/Workspaces/eq",
    ])
    .expect("parse show-chrome =val");
    match cmd_eq {
        Command::ShowChrome(a) => {
            assert_eq!(a.session.as_deref(), Some("internal-1"));
            assert_eq!(a.url.as_deref(), Some("bareChatId99"));
            assert_eq!(a.cwd.as_deref(), Some("C:/Workspaces/eq"));
            assert!(!a.json);
        }
        other => panic!("expected ShowChrome, got {:?}", other),
    }

    assert_eq!(
        parse_args(["gemini-web-acp", "show-chrome", "--help"]).unwrap(),
        Command::Help(Some("show-chrome".to_string()))
    );
}

#[test]
fn extract_gemini_chat_id_supports_app_and_gem_urls() {
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/app/abc123_XYZ-9"),
        Some("abc123_XYZ-9".to_string())
    );
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/u/1/app/abc123?hl=en#frag"),
        Some("abc123".to_string())
    );
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/gem/my_gem_01/chat987654"),
        Some("chat987654".to_string())
    );
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/u/0/gem/my-gem/chat_ab-12?hl=zh"),
        Some("chat_ab-12".to_string())
    );
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/gem/only-gem-no-chat"),
        None
    );
    assert_eq!(extract_gemini_chat_id("https://gemini.google.com/app"), None);
    assert_eq!(
        extract_gemini_chat_id("https://example.com/gem/g1/c1"),
        None
    );
}

#[test]
fn resolve_show_target_respects_priority_and_cwd_normalization() {
    let sessions = vec![
        make_session(
            "int-1",
            Some("orca-1"),
            r"C:\Workspaces\ProjectA\",
            Some("https://gemini.google.com/app/chat_old"),
            100,
        ),
        make_session(
            "int-2",
            Some("orca-2"),
            r"C:/Workspaces/ProjectA",
            Some("https://gemini.google.com/gem/gem42/chat_newest"),
            300,
        ),
        make_session(
            "int-no-url",
            Some("orca-no-url"),
            r"C:\Workspaces\ProjectA",
            None,
            500,
        ),
        make_session(
            "int-only",
            None,
            r"C:\Workspaces\ProjectB",
            Some("https://gemini.google.com/app/chat_b"),
            200,
        ),
    ];

    // 1. Explicit --url (full URL) takes top priority
    assert_eq!(
        resolve_show_target(
            &sessions,
            Some("https://gemini.google.com/app/explicit_1"),
            Some("orca-1"),
            Some(r"C:\Workspaces\ProjectA")
        ),
        ResolvedShowTarget::Url {
            matched_session_id: None,
            orca_session_id: None,
            conversation_url: "https://gemini.google.com/app/explicit_1".to_string(),
            chat_id: Some("explicit_1".to_string()),
        }
    );

    // 1b. Explicit --url accepts bare chat ID
    assert_eq!(
        resolve_show_target(&sessions, Some("bare_chat_77"), None, None),
        ResolvedShowTarget::Url {
            matched_session_id: None,
            orca_session_id: None,
            conversation_url: "https://gemini.google.com/app/bare_chat_77".to_string(),
            chat_id: Some("bare_chat_77".to_string()),
        }
    );

    // 2a. --session matches orca_session_id first
    assert_eq!(
        resolve_show_target(&sessions, None, Some("orca-2"), None),
        ResolvedShowTarget::Url {
            matched_session_id: Some("int-2".to_string()),
            orca_session_id: Some("orca-2".to_string()),
            conversation_url: "https://gemini.google.com/gem/gem42/chat_newest".to_string(),
            chat_id: Some("chat_newest".to_string()),
        }
    );

    // 2b. --session matches internal session_id
    assert_eq!(
        resolve_show_target(&sessions, None, Some("int-only"), None),
        ResolvedShowTarget::Url {
            matched_session_id: Some("int-only".to_string()),
            orca_session_id: None,
            conversation_url: "https://gemini.google.com/app/chat_b".to_string(),
            chat_id: Some("chat_b".to_string()),
        }
    );

    // 2c. --session matched record without conversation_url reports NoConversationUrl (does NOT fall back to cwd)
    assert_eq!(
        resolve_show_target(
            &sessions,
            None,
            Some("orca-no-url"),
            Some(r"C:\Workspaces\ProjectA")
        ),
        ResolvedShowTarget::NoConversationUrl {
            matched_session_id: Some("int-no-url".to_string()),
            orca_session_id: Some("orca-no-url".to_string()),
        }
    );

    // 2d. --session not found without --cwd -> NotFound
    assert!(matches!(
        resolve_show_target(&sessions, None, Some("orca-unknown"), None),
        ResolvedShowTarget::NotFound { .. }
    ));

    // 3. --cwd fallback picks newest session with non-empty conversation_url (ignoring newer no-url record)
    assert_eq!(
        resolve_show_target(
            &sessions,
            None,
            Some("orca-unknown"),
            Some(r"\\?\c:\workspaces\projecta\")
        ),
        ResolvedShowTarget::Url {
            matched_session_id: Some("int-2".to_string()),
            orca_session_id: Some("orca-2".to_string()),
            conversation_url: "https://gemini.google.com/gem/gem42/chat_newest".to_string(),
            chat_id: Some("chat_newest".to_string()),
        }
    );

    // 4. No flags -> NoTarget
    assert_eq!(
        resolve_show_target(&sessions, None, None, None),
        ResolvedShowTarget::NoTarget
    );

    // Path normalization check
    #[cfg(windows)]
    assert_eq!(
        normalize_cwd_for_match(r"\\?\C:\Workspaces\Demo\"),
        normalize_cwd_for_match("c:/workspaces/demo")
    );
}

#[tokio::test]
async fn activate_or_open_cdp_tab_activates_existing_and_opens_missing_tab() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_requests);

    let server = std::thread::spawn(move || {
        // Serve up to 6 HTTP requests for both test phases
        for _ in 0..6 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first_line = req.lines().next().unwrap_or("").to_string();
            seen_clone.lock().unwrap().push(first_line.clone());

            let (status, body) = if first_line.starts_with("GET /json/list ") {
                (
                    "200 OK",
                    r#"[
                        {"id":"tab-other","type":"page","title":"Other","url":"https://example.com"},
                        {"id":"tab-gem-1","type":"page","title":"Gemini","url":"https://gemini.google.com/gem/g1/chat_existing"}
                    ]"#
                    .to_string(),
                )
            } else if first_line.starts_with("GET /json/activate/") {
                ("200 OK", "Target activated".to_string())
            } else if first_line.starts_with("GET /json/version ") {
                // Simulate no browser WS URL so create_tab cleanly falls back to PUT /json/new
                (
                    "200 OK",
                    r#"{"Browser":"Chrome/159.0.0.0","webSocketDebuggerUrl":""}"#.to_string(),
                )
            } else if first_line.starts_with("PUT /json/new?") {
                (
                    "200 OK",
                    r#"{"id":"tab-new-99","type":"page","url":"https://gemini.google.com/app/chat_missing"}"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", "not found".to_string())
            };

            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let cdp = CdpClient::new(format!("http://127.0.0.1:{}", port));

    // Phase 1: Existing tab -> Activated via GET /json/activate/tab-gem-1
    let (act1, id1) = activate_or_open_cdp_tab(
        &cdp,
        "https://gemini.google.com/gem/g1/chat_existing",
        Some("chat_existing"),
    )
    .await
    .expect("activate existing tab");
    assert_eq!(act1, ShowChromeTabAction::Activated);
    assert_eq!(id1, "tab-gem-1");

    // Phase 2: Missing tab -> Opened via PUT /json/new?... then activated
    let (act2, id2) = activate_or_open_cdp_tab(
        &cdp,
        "https://gemini.google.com/app/chat_missing",
        Some("chat_missing"),
    )
    .await
    .expect("open missing tab");
    assert_eq!(act2, ShowChromeTabAction::Opened);
    assert_eq!(id2, "tab-new-99");

    let _ = server.join();
    let reqs = seen_requests.lock().unwrap();
    assert!(reqs.iter().any(|r| r.starts_with("GET /json/activate/tab-gem-1 ")));
    assert!(reqs
        .iter()
        .any(|r| r.starts_with("PUT /json/new?https://gemini.google.com/app/chat_missing ")));
    assert!(reqs.iter().any(|r| r.starts_with("GET /json/activate/tab-new-99 ")));
}

#[test]
fn autostart_vbs_uses_utf16_le_bom_and_handles_non_ascii_paths() {
    let base = tempdir().unwrap();
    let non_ascii_dir = base.path().join("测试用户").join("数据目录");
    let opts = AutostartScriptOptions {
        exe_path: PathBuf::from(r"C:\Apps\工具\gemini-web-acp.exe"),
        data_dir: non_ascii_dir.clone(),
        port: 9223,
        watch_deletes: true,
    };

    let (vbs_path, ps1_path) = write_launcher_scripts(&opts).expect("write non-ASCII scripts");
    let raw = std::fs::read(&vbs_path).expect("read raw vbs");
    assert!(
        raw.len() >= 4 && raw[0] == 0xFF && raw[1] == 0xFE,
        "VBS must start with UTF-16 LE BOM (0xFF, 0xFE)"
    );

    let decoded = decode_utf16_le_with_bom(&raw).expect("decode UTF-16 LE VBS");
    assert!(decoded.contains("测试用户"));
    assert!(decoded.contains("数据目录"));
    assert!(decoded.contains(&ps1_path.to_string_lossy().as_ref()));

    // Round-trip encode/decode check
    let sample = "路径: C:\\用户\\测试\\autostart-launcher.ps1";
    assert_eq!(
        decode_utf16_le_with_bom(&encode_utf16_le_with_bom(sample)).unwrap(),
        sample
    );
}

#[test]
fn autostart_ps1_format_process_args_quotes_trailing_backslashes_correctly() {
    let ps1 = render_launcher_ps1(&AutostartScriptOptions {
        exe_path: PathBuf::from(r"C:\My Tools\gemini-web-acp.exe"),
        data_dir: PathBuf::from(r"C:\My Data\"),
        port: 9223,
        watch_deletes: true,
    });
    assert!(ps1.contains(r#"$q = $a -replace '(\\*)"', '$1$1\"'"#));
    assert!(ps1.contains(r#"$q = $q -replace '(\\+)$', '$1$1'"#));

    #[cfg(windows)]
    {
        // Execute Format-ProcessArgs directly in PowerShell 5.1 to verify exact CommandLineToArgvW quoting
        let script = r#"
function Format-ProcessArgs {
    param([string[]]$ArgList)
    $escaped = foreach ($a in $ArgList) {
        if ($a -eq '') {
            '""'
        } elseif ($a -match '[\s"]') {
            $q = $a -replace '(\\*)"', '$1$1\"'
            $q = $q -replace '(\\+)$', '$1$1'
            '"' + $q + '"'
        } else {
            $a
        }
    }
    return ($escaped -join ' ')
}
Format-ProcessArgs -ArgList @('--data-dir', 'C:\My Data\', '--note', 'a \"quoted\" \end\', '')
"#;
        let out = StdCommand::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .expect("run powershell Format-ProcessArgs test");
        assert!(
            out.status.success(),
            "PowerShell failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let formatted = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(
            formatted,
            r#"--data-dir "C:\My Data\\" --note "a \\\"quoted\\\" \end\\" """#
        );
    }
}

#[test]
fn background_sync_deletes_honors_grace_secs_env_var() {
    let dir = tempdir().unwrap();
    // Write a config.json grace value of 42s; env var should override it
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "sync_delete_grace_secs": 42 }"#,
    )
    .unwrap();

    let prev = std::env::var_os("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS");
    std::env::set_var("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS", "7");
    let resolved = resolve_background_sync_delete_grace_secs(dir.path());
    match prev {
        Some(v) => std::env::set_var("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS", v),
        None => std::env::remove_var("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS"),
    }
    assert_eq!(resolved, 7);
}

#[test]
fn read_only_subcommands_never_create_or_mutate_config_or_sessions_json() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.json");
    let sessions_path = dir.path().join("sessions.json");
    let data_dir_str = dir.path().to_string_lossy().into_owned();

    // 1. On an empty data_dir, none of these read-only subcommands may create config.json
    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "doctor",
            "--cdp-url",
            "http://127.0.0.1:1",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run doctor");
    assert!(
        !cfg_path.exists(),
        "doctor must not create config.json"
    );

    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["sync-deletes", "--history", "--data-dir", &data_dir_str])
        .output()
        .expect("run sync-deletes --history");
    assert!(
        !cfg_path.exists(),
        "sync-deletes --history must not create config.json"
    );

    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "sync-deletes",
            "--dry-run",
            "--orca-db",
            &dir.path().join("nonexistent.db").to_string_lossy(),
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run sync-deletes --dry-run");
    assert!(
        !cfg_path.exists(),
        "sync-deletes --dry-run must not create config.json"
    );

    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "autostart",
            "status",
            "--port",
            "1",
            "--task-name",
            "GeminiWebAcp-ReadOnly-Test-99999",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run autostart status");
    assert!(
        !cfg_path.exists(),
        "autostart status must not create config.json"
    );

    let show_out = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "show-chrome",
            "--port",
            "1",
            "--session",
            "missing-session",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run show-chrome");
    assert!(
        !cfg_path.exists(),
        "show-chrome must not create config.json"
    );
    assert!(
        !sessions_path.exists(),
        "show-chrome must not create sessions.json"
    );
    // Verify show-chrome --json still emits valid JSON even when Chrome is not running
    let show_json: serde_json::Value =
        serde_json::from_slice(&show_out.stdout).expect("show-chrome --json valid JSON");
    assert_eq!(show_json["window_shown"], false);
    assert_eq!(show_json["tab_action"], "not_found");

    // 2. When config.json & sessions.json already exist, read-only commands must preserve exact bytes
    let initial_cfg = "{\n  \"cdp_url\": \"http://127.0.0.1:1\"\n}\n";
    std::fs::write(&cfg_path, initial_cfg).unwrap();
    let store = SessionStore::new(dir.path()).unwrap();
    store
        .save(&make_session(
            "s-ro-1",
            Some("orca-ro-1"),
            r"C:\Workspaces\ro",
            Some("https://gemini.google.com/app/ro_chat"),
            1234,
        ))
        .unwrap();
    let initial_sessions = std::fs::read_to_string(&sessions_path).unwrap();
    assert_eq!(load_sessions_readonly(dir.path()).unwrap().len(), 1);

    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["doctor", "--port", "1", "--data-dir", &data_dir_str])
        .output()
        .unwrap();
    let _ = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "show-chrome",
            "--port",
            "1",
            "--session",
            "orca-ro-1",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .unwrap();

    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_cfg);
    assert_eq!(
        std::fs::read_to_string(&sessions_path).unwrap(),
        initial_sessions
    );
}

#[test]
fn multi_session_candidates_cross_check_orca_sqlite_activity_read_only() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain.db");

    #[cfg(windows)]
    {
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
            let hmod = LoadLibraryA(CString::new("winsqlite3.dll").unwrap().as_ptr());
            assert!(!hmod.is_null());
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
            let mut db: *mut c_void = std::ptr::null_mut();
            let path_c = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
            assert_eq!(open(path_c.as_ptr(), &mut db), SQLITE_OK);
            let sql = CString::new(
                "CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);\
                 CREATE TABLE journal_chat_state (session_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, last_activity_at INTEGER NOT NULL);\
                 INSERT INTO agent_session_records VALUES ('orca-a', '{\"updatedAt\": 1700000100000}');\
                 INSERT INTO agent_session_records VALUES ('orca-b', '{\"updatedAt\": 1700000200000}');\
                 INSERT INTO journal_chat_state VALUES ('orca-a', 'ws-1', 1700000100000);\
                 INSERT INTO journal_chat_state VALUES ('orca-b', 'ws-1', 1700000900000);",
            )
            .unwrap();
            assert_eq!(
                exec(
                    db,
                    sql.as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                SQLITE_OK
            );
            close(db);
            FreeLibrary(hmod);
        }
    }

    let sessions = vec![
        make_session(
            "int-a",
            Some("orca-a"),
            r"C:\Workspaces\BotFolder",
            Some("https://gemini.google.com/app/chat_a"),
            100,
        ),
        make_session(
            "int-b",
            Some("orca-b"),
            r"C:\Workspaces\BotFolder",
            Some("https://gemini.google.com/app/chat_b"),
            100,
        ),
    ];

    let candidates = vec!["orca-a".to_string(), "orca-b".to_string()];
    #[cfg(windows)]
    let activity = query_orca_session_activity_ms(&db_path, &candidates).expect("query activity");
    #[cfg(not(windows))]
    let activity = HashMap::from([
        ("orca-a".to_string(), 1_700_000_100_000u64),
        ("orca-b".to_string(), 1_700_000_900_000u64),
    ]);

    assert_eq!(activity.get("orca-b").copied(), Some(1_700_000_900_000));
    let resolved = resolve_show_target_from_candidates(&sessions, None, &candidates, None, &activity);
    assert_eq!(
        resolved,
        ResolvedShowTarget::Url {
            matched_session_id: Some("int-b".to_string()),
            orca_session_id: Some("orca-b".to_string()),
            conversation_url: "https://gemini.google.com/app/chat_b".to_string(),
            chat_id: Some("chat_b".to_string()),
        }
    );

    // Ensure HashMap import is used on Windows too
    let _empty: HashMap<String, u64> = HashMap::new();
    let _ = resolve_show_target_from_candidates(&sessions, None, &candidates, None, &_empty);
}

#[test]
fn show_chrome_require_target_flag_and_early_exit_without_showing_chrome() {
    let cmd = parse_args([
        "gemini-web-acp",
        "show-chrome",
        "--session",
        "orca-missing",
        "--require-target",
        "--json",
    ])
    .expect("parse --require-target");
    match cmd {
        Command::ShowChrome(a) => {
            assert!(a.require_target);
            assert!(a.json);
        }
        other => panic!("expected ShowChrome, got {:?}", other),
    }

    let dir = tempdir().unwrap();
    let data_dir_str = dir.path().to_string_lossy().into_owned();
    let store = SessionStore::new(dir.path()).unwrap();
    store
        .save(&make_session(
            "s-no-url",
            Some("orca-no-url"),
            r"C:\Workspaces\Empty",
            None,
            1000,
        ))
        .unwrap();

    // 1. Missing session with --require-target -> exit 0, ok: true, window_shown: false, tab_action: not_found
    let out_not_found = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "show-chrome",
            "--port",
            "1",
            "--session",
            "orca-does-not-exist",
            "--require-target",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run show-chrome --require-target not_found");
    assert!(
        out_not_found.status.success(),
        "expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out_not_found.stderr)
    );
    let j1: serde_json::Value =
        serde_json::from_slice(&out_not_found.stdout).expect("valid JSON");
    assert_eq!(j1["ok"], true);
    assert_eq!(j1["window_shown"], false);
    assert_eq!(j1["tab_action"], "not_found");

    // 2. Matched session with no conversation_url + --require-target -> exit 0, ok: true, window_shown: false, no_conversation_url
    let out_no_url = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "show-chrome",
            "--port",
            "1",
            "--session",
            "orca-no-url",
            "--require-target",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run show-chrome --require-target no_conversation_url");
    assert!(out_no_url.status.success());
    let j2: serde_json::Value = serde_json::from_slice(&out_no_url.stdout).expect("valid JSON");
    assert_eq!(j2["ok"], true);
    assert_eq!(j2["window_shown"], false);
    assert_eq!(j2["tab_action"], "no_conversation_url");
    assert_eq!(j2["matched_session_id"], "s-no-url");

    // 3. No flags at all + --require-target -> exit 0, ok: true, window_shown: false, not_found
    let out_no_target = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "show-chrome",
            "--port",
            "1",
            "--require-target",
            "--json",
            "--data-dir",
            &data_dir_str,
        ])
        .output()
        .expect("run show-chrome --require-target no_target");
    assert!(out_no_target.status.success());
    let j3: serde_json::Value =
        serde_json::from_slice(&out_no_target.stdout).expect("valid JSON");
    assert_eq!(j3["ok"], true);
    assert_eq!(j3["window_shown"], false);
    assert_eq!(j3["tab_action"], "not_found");
}

#[test]
fn load_sessions_readonly_treats_sessions_json_as_authoritative_over_legacy_files() {
    let dir = tempdir().unwrap();
    let legacy_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_rec = make_session(
        "legacy-ghost",
        Some("orca-legacy-ghost"),
        r"C:\Workspaces\Bot",
        Some("https://gemini.google.com/app/deleted_ghost_chat"),
        500,
    );
    std::fs::write(
        legacy_dir.join("legacy-ghost.json"),
        serde_json::to_string_pretty(&legacy_rec).unwrap(),
    )
    .unwrap();

    // Before sessions.json exists, legacy fallback still works
    let before = load_sessions_readonly(dir.path()).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].session_id, "legacy-ghost");

    // Once sessions.json exists, it is authoritative and deleted/ancient legacy files do NOT hijack
    let store = SessionStore::new(dir.path()).unwrap();
    store
        .save(&make_session(
            "live-sess",
            Some("orca-live"),
            r"C:\Workspaces\Bot",
            Some("https://gemini.google.com/app/live_chat"),
            1000,
        ))
        .unwrap();
    let after = load_sessions_readonly(dir.path()).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].session_id, "live-sess");
}

#[test]
fn bare_app_url_detection_and_strict_chat_id_tab_reuse_and_hygiene() {
    assert!(is_bare_gemini_app_url("https://gemini.google.com/app"));
    assert!(is_bare_gemini_app_url("https://gemini.google.com/app/"));
    assert!(is_bare_gemini_app_url("https://gemini.google.com/app?hl=zh"));
    assert!(is_bare_gemini_app_url("https://gemini.google.com/u/0/app"));
    assert!(is_bare_gemini_app_url("https://gemini.google.com/u/2/app/"));
    assert!(!is_bare_gemini_app_url(
        "https://gemini.google.com/app/5974790c716c410c"
    ));
    assert!(!is_bare_gemini_app_url(
        "https://gemini.google.com/gem/mygem/abc123"
    ));
    assert!(!is_bare_gemini_app_url("https://gemini.google.com/usage"));
    assert!(!is_bare_gemini_app_url("https://example.com/app"));

    let make_target = |id: &str, url: &str| CdpTarget {
        id: id.to_string(),
        target_type: "page".to_string(),
        title: "Gemini".to_string(),
        url: url.to_string(),
        web_socket_debugger_url: None,
    };

    // 1. Strict chat_id deduplication adopts unmanaged tab + schedules idle duplicate & extra bare /app closure
    let targets = vec![
        make_target("t-unmanaged-chat", "https://gemini.google.com/app/chat_dup"),
        make_target("t-dup-chat-2", "https://gemini.google.com/app/chat_dup"),
        make_target("t-bare-1", "https://gemini.google.com/app"),
        make_target("t-bare-2", "https://gemini.google.com/app"),
        make_target("t-bare-busy", "https://gemini.google.com/app"),
    ];
    let managed = vec![ManagedTab {
        target_id: "t-bare-busy".to_string(),
        session_id: "other-active".to_string(),
        url: "https://gemini.google.com/app".to_string(),
        last_used_ms: 999,
        busy: true,
    }];
    let plan = select_reusable_tab_for_session(
        &targets,
        &managed,
        "sess-1",
        None,
        "https://gemini.google.com/app/chat_dup",
    );
    assert_eq!(plan.reuse_target_id.as_deref(), Some("t-unmanaged-chat"));
    assert!(!plan.needs_navigate);
    assert_eq!(plan.duplicate_chat_tabs_to_close, vec!["t-dup-chat-2"]);
    // Keeps t-bare-1 (1 idle bare /app) and t-bare-busy (busy), closes only t-bare-2
    assert_eq!(plan.extra_bare_app_tabs_to_close, vec!["t-bare-2"]);

    // 2. Starting a new chat (/app) reuses idle bare /app tab and NEVER steals a busy bare /app tab
    let new_chat_targets = vec![
        make_target("t-bare-busy", "https://gemini.google.com/app"),
        make_target("t-bare-idle", "https://gemini.google.com/app"),
    ];
    let plan_new = select_reusable_tab_for_session(
        &new_chat_targets,
        &managed,
        "sess-new",
        None,
        "https://gemini.google.com/app",
    );
    assert_eq!(plan_new.reuse_target_id.as_deref(), Some("t-bare-idle"));
    assert!(!plan_new.needs_navigate);
    assert!(plan_new.extra_bare_app_tabs_to_close.is_empty());

    // 3. If user manually closed a session's tab and no bare /app tab exists -> returns None so caller creates fresh tab
    let other_only = vec![make_target(
        "t-other-chat",
        "https://gemini.google.com/app/unrelated_chat",
    )];
    let stale_managed = vec![ManagedTab {
        target_id: "t-closed-by-user".to_string(),
        session_id: "sess-resumed".to_string(),
        url: "https://gemini.google.com/app/resumed_chat".to_string(),
        last_used_ms: 500,
        busy: false,
    }];
    let plan_reopen = select_reusable_tab_for_session(
        &other_only,
        &stale_managed,
        "sess-resumed",
        Some("t-closed-by-user"),
        "https://gemini.google.com/app/resumed_chat",
    );
    assert_eq!(plan_reopen.reuse_target_id, None);

    // 4. Bare /app hygiene NEVER closes the last remaining page tab in Chrome
    let single_bare = vec![make_target("t-only", "https://gemini.google.com/app")];
    assert!(plan_extra_bare_app_tabs_to_close(&single_bare, &[], &HashSet::new(), 0, 0).is_empty());
}

#[tokio::test]
async fn activate_or_open_cdp_tab_managed_registers_tab_and_preserves_busy_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_requests);

    let server = std::thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first_line = req.lines().next().unwrap_or("").to_string();
            seen_clone.lock().unwrap().push(first_line.clone());

            let (status, body) = if first_line.starts_with("GET /json/list ") {
                (
                    "200 OK",
                    r#"[
                        {"id":"tab-busy-1","type":"page","title":"Busy","url":"https://gemini.google.com/app/busy_chat"},
                        {"id":"tab-old-idle","type":"page","title":"Old","url":"https://gemini.google.com/app/old_chat"}
                    ]"#
                    .to_string(),
                )
            } else if first_line.starts_with("GET /json/activate/") {
                ("200 OK", "Target activated".to_string())
            } else if first_line.starts_with("GET /json/version ") {
                (
                    "200 OK",
                    r#"{"Browser":"Chrome/159.0.0.0","webSocketDebuggerUrl":""}"#.to_string(),
                )
            } else if first_line.starts_with("PUT /json/new?") {
                (
                    "200 OK",
                    r#"{"id":"tab-opened-1","type":"page","url":"https://gemini.google.com/app/new_chat"}"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", "not found".to_string())
            };

            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let dir = tempdir().unwrap();
    let store = ManagedTabStore::new(dir.path());
    store
        .upsert(
            "tab-busy-1",
            "sess-busy",
            "https://gemini.google.com/app/busy_chat",
            true,
            None,
        )
        .unwrap();
    store
        .upsert(
            "tab-old-idle",
            "sess-old",
            "https://gemini.google.com/app/old_chat",
            false,
            None,
        )
        .unwrap();

    let cdp = CdpClient::new(format!("http://127.0.0.1:{}", port));

    // Phase 1: Activating a busy tab must preserve busy=true
    let (act1, id1) = activate_or_open_cdp_tab_managed(
        &cdp,
        "https://gemini.google.com/app/busy_chat",
        Some("busy_chat"),
        "sess-busy",
        &store,
        2,
    )
    .await
    .expect("activate busy tab");
    assert_eq!(act1, ShowChromeTabAction::Activated);
    assert_eq!(id1, "tab-busy-1");
    let tabs_after_1 = store.list();
    let busy_tab = tabs_after_1.iter().find(|t| t.target_id == "tab-busy-1").unwrap();
    assert!(busy_tab.busy, "focusing an active tab must NOT clear busy=true");

    // Phase 2: Opening a new tab with max_open_tabs=2 evicts tab-old-idle (NOT tab-busy-1) and registers tab-opened-1 with busy=false
    let (act2, id2) = activate_or_open_cdp_tab_managed(
        &cdp,
        "https://gemini.google.com/app/new_chat",
        Some("new_chat"),
        "sess-new",
        &store,
        2,
    )
    .await
    .expect("open new managed tab");
    assert_eq!(act2, ShowChromeTabAction::Opened);
    assert_eq!(id2, "tab-opened-1");
    let tabs_after_2 = store.list();
    assert!(tabs_after_2.iter().any(|t| t.target_id == "tab-busy-1" && t.busy));
    assert!(tabs_after_2.iter().any(|t| t.target_id == "tab-opened-1" && !t.busy));
    assert!(
        !tabs_after_2.iter().any(|t| t.target_id == "tab-old-idle"),
        "oldest idle managed tab should be evicted from ManagedTabStore"
    );

    drop(server);
}

#[test]
fn orca_sqlite_activity_query_fails_open_when_journal_chat_state_absent() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain-only-records.db");

    #[cfg(windows)]
    {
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
            let hmod = LoadLibraryA(CString::new("winsqlite3.dll").unwrap().as_ptr());
            assert!(!hmod.is_null());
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
            let mut db: *mut c_void = std::ptr::null_mut();
            let path_c = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
            assert_eq!(open(path_c.as_ptr(), &mut db), SQLITE_OK);
            let sql = CString::new(
                "CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);\
                 INSERT INTO agent_session_records VALUES ('orca-only-rec', '{\"updatedAt\": 1700000555000}');",
            )
            .unwrap();
            assert_eq!(
                exec(
                    db,
                    sql.as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut()
                ),
                SQLITE_OK
            );
            close(db);
            FreeLibrary(hmod);
        }

        let res = query_orca_session_activity_ms(&db_path, &["orca-only-rec".to_string()])
            .expect("query without journal_chat_state");
        assert_eq!(res.get("orca-only-rec").copied(), Some(1_700_000_555_000));
    }
}
