use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    resolve_auto_sync_deletes, ModelChoice, PersistedConfig, SessionMode,
};
use gemini_web_acp::gemini_web::extract_gemini_chat_id;
use gemini_web_acp::selectors::{
    classify_delete_confirm_button, classify_delete_menu_item, DeleteMatchSignal, SelectorsConfig,
};
use gemini_web_acp::session::{SessionRecord, SessionStore};
use gemini_web_acp::sync_deletes::{
    plan_sync_deletes, query_orca_session_ids, try_claim_sync_slot,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command as StdCommand, Stdio};
use tempfile::tempdir;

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
        cwd: "D:\\repo".to_string(),
        model: ModelChoice::Neon,
        session_mode: SessionMode::Task,
        conversation_url: conversation_url.map(|s| s.to_string()),
        orca_session_id: orca_session_id.map(|s| s.to_string()),
        orca_confirmed_present,
        context_injected: false,
        context_deferred: false,
        history: Vec::new(),
        created_at_secs,
        updated_at_secs,
    }
}

#[test]
fn session_record_backward_compat_and_delete() {
    let legacy_json = r#"{
        "session_id": "legacy-1",
        "cwd": "D:\\work",
        "model": "neon",
        "conversation_url": "https://gemini.google.com/app/abc12345",
        "created_at_secs": 1000,
        "updated_at_secs": 1005
    }"#;
    let rec: SessionRecord = serde_json::from_str(legacy_json).expect("legacy parse");
    assert_eq!(rec.orca_session_id, None);
    assert!(!rec.orca_confirmed_present);

    let dir = tempdir().unwrap();
    let store = SessionStore::new(dir.path()).unwrap();
    let created = store
        .create_with_mode_and_orca_id(
            "D:\\work".to_string(),
            ModelChoice::Neon,
            SessionMode::Task,
            Some("orca-uuid-1".to_string()),
        )
        .unwrap();
    assert_eq!(created.orca_session_id.as_deref(), Some("orca-uuid-1"));
    assert!(!created.orca_confirmed_present);

    let loaded = store.load(&created.session_id).unwrap().unwrap();
    assert_eq!(loaded.orca_session_id.as_deref(), Some("orca-uuid-1"));

    let removed = store.delete(&created.session_id).unwrap();
    assert!(removed.is_some());
    assert!(store.load(&created.session_id).unwrap().is_none());
    // Idempotent second delete
    assert!(store.delete(&created.session_id).unwrap().is_none());
}

#[test]
fn persisted_config_auto_sync_deletes_default_and_override() {
    let dir = tempdir().unwrap();
    // Legacy config.json without auto_sync_deletes defaults to true
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "cdp_url": "http://127.0.0.1:9223" }"#,
    )
    .unwrap();
    let cfg: PersistedConfig =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap())
            .unwrap();
    assert!(cfg.auto_sync_deletes);
    assert!(resolve_auto_sync_deletes(None, None, dir.path()));

    // Explicit false in config.json
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "auto_sync_deletes": false }"#,
    )
    .unwrap();
    assert!(!resolve_auto_sync_deletes(None, None, dir.path()));
    // Env overrides config.json
    assert!(resolve_auto_sync_deletes(None, Some(true), dir.path()));
    // CLI overrides env
    assert!(!resolve_auto_sync_deletes(
        Some(false),
        Some(true),
        dir.path()
    ));
}

#[test]
fn cli_parses_sync_deletes_subcommand_and_flags() {
    let cmd = parse_args([
        "gemini-web-acp",
        "sync-deletes",
        "--dry-run",
        "--json",
        "--grace-secs",
        "45",
        "--orca-db",
        "C:\\tmp\\agent-session-domain.db",
    ])
    .expect("parse sync-deletes");
    match cmd {
        Command::SyncDeletes(args) => {
            assert!(args.dry_run);
            assert!(args.json);
            assert_eq!(args.grace_secs, 45);
            assert_eq!(
                args.orca_db_path.as_deref(),
                Some(std::path::Path::new("C:\\tmp\\agent-session-domain.db"))
            );
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let cmd2 = parse_args(["gemini-web-acp", "--acp", "--no-auto-sync-deletes"])
        .expect("parse --no-auto-sync-deletes");
    match cmd2 {
        Command::Acp(args) => assert!(!args.auto_sync_deletes),
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn plan_sync_deletes_enforces_all_fail_closed_safety_guards() {
    let now = 2000u64;
    let grace = 300u64;

    let sessions = vec![
        // 1. No orca_session_id -> MUST skip (never touch non-Orca sessions)
        make_record(
            "s-no-orca",
            None,
            Some("https://gemini.google.com/app/chat0001"),
            1000,
            1000,
            false,
        ),
        // 2. No conversation_url -> MUST skip
        make_record("s-no-url", Some("orca-gone-1"), None, 1000, 1000, false),
        // 3. Still present in Orca -> MUST skip & mark confirm_present
        make_record(
            "s-alive",
            Some("orca-alive-1"),
            Some("https://gemini.google.com/app/chat0002"),
            1000,
            1000,
            false,
        ),
        // 4. Gone from Orca, but busy tab -> MUST skip
        make_record(
            "s-busy",
            Some("orca-gone-2"),
            Some("https://gemini.google.com/app/chat0003"),
            1000,
            1000,
            true,
        ),
        // 5. Gone from Orca, but within 5-min grace window -> MUST skip
        make_record(
            "s-young",
            Some("orca-gone-3"),
            Some("https://gemini.google.com/app/chat0004"),
            1800,
            1850,
            false,
        ),
        // 6. Gone from Orca, shares chat_id with s-alive -> MUST skip
        make_record(
            "s-shared",
            Some("orca-gone-4"),
            Some("https://gemini.google.com/app/chat0002"),
            1000,
            1000,
            true,
        ),
        // 7. Gone from Orca, past grace window, idle, unique chat_id -> ELIGIBLE!
        make_record(
            "s-delete-me",
            Some("orca-gone-5"),
            Some("https://gemini.google.com/app/chat9999"),
            1000,
            1200,
            true,
        ),
    ];

    // Guard A: Empty Orca session set -> FAIL-CLOSED abort!
    let empty_orca: HashSet<String> = HashSet::new();
    let busy: HashSet<String> = ["s-busy".to_string()].into_iter().collect();
    let aborted = plan_sync_deletes(&sessions, &empty_orca, &busy, now, grace);
    assert!(aborted.aborted_reason.is_some());
    assert!(aborted.candidates.is_empty());

    // Guard B: Non-empty Orca session set -> strictly select ONLY s-delete-me
    let orca_ids: HashSet<String> = ["orca-alive-1".to_string()].into_iter().collect();
    let plan = plan_sync_deletes(&sessions, &orca_ids, &busy, now, grace);
    assert!(plan.aborted_reason.is_none());
    assert_eq!(plan.skipped_no_orca_id, 1);
    assert_eq!(plan.skipped_no_conversation_url, 1);
    assert_eq!(plan.skipped_still_in_orca, 1);
    assert_eq!(plan.skipped_busy, 1);
    assert_eq!(plan.skipped_within_grace, 1);
    assert_eq!(plan.skipped_shared_chat_id, 1);
    assert_eq!(plan.confirm_present_session_ids, vec!["s-alive"]);
    assert_eq!(plan.candidates.len(), 1);
    assert_eq!(plan.candidates[0].session_id, "s-delete-me");
    assert_eq!(plan.candidates[0].chat_id, "chat9999");
}

#[test]
fn rate_limit_sync_slot_enforces_interval() {
    let dir = tempdir().unwrap();
    assert!(try_claim_sync_slot(dir.path(), 1000, 300));
    assert!(!try_claim_sync_slot(dir.path(), 1100, 300));
    assert!(!try_claim_sync_slot(dir.path(), 1299, 300));
    assert!(try_claim_sync_slot(dir.path(), 1300, 300));
}

#[test]
fn query_orca_session_ids_fails_closed_on_missing_db() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("does-not-exist.db");
    let err = query_orca_session_ids(&missing).unwrap_err();
    assert!(err.contains("not found"));
}

#[test]
fn selector_classification_and_chat_id_extraction() {
    let cfg = SelectorsConfig::embedded_default().expect("embedded selectors");

    // Chat ID extraction
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/app/5e0c222224222bbb"),
        Some("5e0c222224222bbb".to_string())
    );
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/app/abc_123-XYZ?hl=en#top"),
        Some("abc_123-XYZ".to_string())
    );
    assert_eq!(extract_gemini_chat_id("https://gemini.google.com/app"), None);
    assert_eq!(extract_gemini_chat_id("https://example.com/app/abc123"), None);
    assert_eq!(
        extract_gemini_chat_id("https://gemini.google.com/app/bad'quote"),
        None
    );

    // Menu item classification priority
    assert_eq!(
        classify_delete_menu_item(Some("delete-button"), Some("delete"), "Delete", &cfg),
        Some(DeleteMatchSignal::TestId)
    );
    assert_eq!(
        classify_delete_menu_item(None, Some("delete_outline"), "Remove", &cfg),
        Some(DeleteMatchSignal::Icon)
    );
    assert_eq!(
        classify_delete_menu_item(None, None, "删除", &cfg),
        Some(DeleteMatchSignal::Label)
    );
    assert_eq!(
        classify_delete_menu_item(None, None, "Supprimer", &cfg),
        Some(DeleteMatchSignal::Label)
    );
    assert_eq!(
        classify_delete_menu_item(Some("pin-button"), Some("push_pin"), "Pin", &cfg),
        None
    );

    // Confirm dialog button classification (strictly excludes Cancel)
    assert_eq!(
        classify_delete_confirm_button(Some("confirm-button"), "Delete", &cfg),
        Some(DeleteMatchSignal::TestId)
    );
    assert_eq!(
        classify_delete_confirm_button(None, "删除", &cfg),
        Some(DeleteMatchSignal::Label)
    );
    assert_eq!(
        classify_delete_confirm_button(Some("confirm-button"), "Cancel", &cfg),
        None
    );
    assert_eq!(classify_delete_confirm_button(None, "取消", &cfg), None);
}

#[test]
fn acp_mock_session_delete_persists_orca_id_and_deletes_cleanly() {
    let dir = tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");

    let mut child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["--acp", "--mock", "--data-dir"])
        .arg(dir.path())
        .env("ORCA_AGENT_SESSION_ID", "orca-test-session-42")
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
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    let init = read_id(&mut reader, 1);
    assert_eq!(init["result"]["protocolVersion"], 1);

    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": dir.path().to_string_lossy()}}),
    );
    let new_res = read_id(&mut reader, 2);
    let sid = new_res["result"]["sessionId"].as_str().unwrap().to_string();

    // Verify orca_session_id was persisted in sessions.json
    let store = SessionStore::new(dir.path()).unwrap();
    let rec = store.load(&sid).unwrap().expect("session exists");
    assert_eq!(rec.orca_session_id.as_deref(), Some("orca-test-session-42"));

    // Delete the session via ACP session/delete
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/delete", "params": {"sessionId": sid}}),
    );
    let del_res = read_id(&mut reader, 3);
    assert_eq!(del_res["result"], json!({}));
    assert!(store.load(&sid).unwrap().is_none());

    // Idempotent second session/delete returns {}
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 4, "method": "session/delete", "params": {"sessionId": sid}}),
    );
    let del_res2 = read_id(&mut reader, 4);
    assert_eq!(del_res2["result"], json!({}));

    // Missing sessionId returns -32602
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 5, "method": "session/delete", "params": {}}),
    );
    let err_res = read_id(&mut reader, 5);
    assert_eq!(err_res["error"]["code"], -32602);

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());
}


#[test]
fn plan_sync_deletes_enforces_orca_confirmed_present_guard() {
    let now = 3000u64;
    let grace = 300u64;

    // (a) orca_confirmed_present == false + absent from Orca DB + past grace_secs -> strictly skipped, 0 candidates
    let unconfirmed_absent = vec![make_record(
        "s-unconfirmed-absent",
        Some("orca-never-seen"),
        Some("https://gemini.google.com/app/chat_unconf_1"),
        1000,
        1000,
        false,
    )];
    let orca_ids: HashSet<String> = ["orca-other-alive".to_string()].into_iter().collect();
    let busy: HashSet<String> = HashSet::new();
    let plan_a = plan_sync_deletes(&unconfirmed_absent, &orca_ids, &busy, now, grace);
    assert!(plan_a.aborted_reason.is_none());
    assert!(plan_a.candidates.is_empty());
    assert_eq!(plan_a.skipped_unconfirmed_present, 1);

    // (b) orca_confirmed_present == false + present in Orca DB -> promoted to true, 0 candidates
    let dir = tempdir().unwrap();
    let store = SessionStore::new(dir.path()).unwrap();
    let created = store
        .create_with_mode_and_orca_id(
            "D:\\repo".to_string(),
            ModelChoice::Neon,
            SessionMode::Task,
            Some("orca-present-1".to_string()),
        )
        .unwrap();
    store
        .update(&created.session_id, |r| {
            r.conversation_url = Some("https://gemini.google.com/app/chat_confirm_1".to_string());
            r.created_at_secs = 1000;
            r.updated_at_secs = 1000;
        })
        .unwrap();
    let loaded_before = store.load(&created.session_id).unwrap().unwrap();
    assert!(!loaded_before.orca_confirmed_present);

    let orca_ids_b: HashSet<String> = ["orca-present-1".to_string()].into_iter().collect();
    let plan_b = plan_sync_deletes(&[loaded_before], &orca_ids_b, &busy, now, grace);
    assert!(plan_b.aborted_reason.is_none());
    assert!(plan_b.candidates.is_empty());
    assert_eq!(plan_b.skipped_still_in_orca, 1);
    assert_eq!(plan_b.confirm_present_session_ids, vec![created.session_id.clone()]);

    // Simulate non-dry-run persistence of promotion
    for sid in &plan_b.confirm_present_session_ids {
        store
            .update(sid, |r| {
                r.orca_confirmed_present = true;
            })
            .unwrap();
    }
    let loaded_after = store.load(&created.session_id).unwrap().unwrap();
    assert!(loaded_after.orca_confirmed_present);

    // (c) orca_confirmed_present == true + absent from Orca DB + past grace_secs -> emitted as DeleteCandidate
    let now_after = loaded_after.updated_at_secs + grace + 1;
    let plan_c = plan_sync_deletes(&[loaded_after], &orca_ids, &busy, now_after, grace);
    assert!(plan_c.aborted_reason.is_none());
    assert_eq!(plan_c.skipped_unconfirmed_present, 0);
    assert_eq!(plan_c.candidates.len(), 1);
    assert_eq!(plan_c.candidates[0].session_id, created.session_id);
    assert_eq!(plan_c.candidates[0].chat_id, "chat_confirm_1");
    assert!(plan_c.candidates[0].orca_confirmed_present);
}

#[test]
fn sidebar_delete_js_expressions_scope_queries_to_sidebar_container() {
    let cfg = SelectorsConfig::embedded_default().expect("embedded selectors");
    assert!(
        cfg.sidebar_containers.iter().any(|s| s.contains("bard-sidenav")),
        "sidebar_containers should include bard-sidenav"
    );
    assert!(
        cfg.sidebar_containers
            .iter()
            .any(|s| s.contains("side-navigation-v2")),
        "sidebar_containers should include side-navigation-v2"
    );

    let ensure_expr =
        gemini_web_acp::gemini_web::build_ensure_sidebar_expr(&cfg).expect("ensure_sidebar_expr");
    let step1_expr = gemini_web_acp::gemini_web::build_step1_find_and_open_menu_expr(
        &cfg,
        "5e0c222224222bbb",
    )
    .expect("step1_find_and_open_menu_expr");
    let verify_expr =
        gemini_web_acp::gemini_web::build_verify_gone_expr(&cfg, "5e0c222224222bbb")
            .expect("verify_gone_expr");

    for (name, expr) in [
        ("ensure_sidebar_expr", ensure_expr),
        ("step1_find_and_open_menu_expr", step1_expr),
        ("verify_gone_expr", verify_expr),
    ] {
        assert!(
            !expr.contains("document.querySelectorAll('a[href*=\"/app/\"]')"),
            "{} must not query document globally for /app/ links",
            name
        );
        assert!(
            !expr.contains("document.querySelectorAll(\"a[href*='/app/']\")"),
            "{} must not query document globally for /app/ links",
            name
        );
        assert!(
            expr.contains("cfg.sidebar_containers"),
            "{} must scope queries using cfg.sidebar_containers",
            name
        );
        assert!(
            expr.contains("root.querySelectorAll('a[href*=\"/app/\"]')"),
            "{} must query /app/ links inside sidebar root container",
            name
        );
        assert!(
            expr.contains("bard-sidenav") && expr.contains("side-navigation-v2"),
            "{} must embed sidebar container selectors from selectors.json",
            name
        );
    }
}
