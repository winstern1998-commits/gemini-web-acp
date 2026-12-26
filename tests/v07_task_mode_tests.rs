use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    build_config_options, load_persisted_config, resolve_default_session_mode,
    save_persisted_binary_path, save_persisted_cdp_url, save_persisted_session_mode,
    version_string, DeliveryMode, ModelChoice, SessionMode,
};
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::session::{SessionRecord, SessionStore};
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome, DEFAULT_STABLE_POLLS,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

fn send_json(stdin: &mut impl Write, val: &Value) {
    let line = serde_json::to_string(val).unwrap();
    writeln!(stdin, "{}", line).unwrap();
    stdin.flush().unwrap();
}

fn read_until_id(reader: &mut BufReader<std::process::ChildStdout>, target_id: i64) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout");
        assert!(n > 0, "unexpected EOF waiting for id={}", target_id);
        let msg: Value = serde_json::from_str(line.trim()).expect("valid json");
        if msg.get("id").and_then(|v| v.as_i64()) == Some(target_id) {
            return msg;
        }
    }
}

#[test]
fn version_string_reports_crate_version_and_orca_compat() {
    let expected = format!("0.68.0 (gemini-web-acp {})", env!("CARGO_PKG_VERSION"));
    assert_eq!(version_string(), expected);
    assert!(version_string().starts_with("0.68.0 (gemini-web-acp "));
    assert!(version_string().ends_with(')'));
}

#[test]
fn session_mode_priority_cli_env_config_default_and_config_preservation() {
    let tmp = TempDir::new().unwrap();

    // 4. Default is Task when nothing is set
    assert_eq!(
        resolve_default_session_mode(None, None, tmp.path()),
        SessionMode::Task
    );

    // 3. config.json default_session_mode overrides default, while preserving cdp_url & binary_path
    save_persisted_cdp_url(tmp.path(), "http://127.0.0.1:9223").unwrap();
    save_persisted_binary_path(
        tmp.path(),
        &PathBuf::from(r"D:\Other\projects\gemini-web-acp\target\release\gemini-web-acp.exe"),
    )
    .unwrap();
    save_persisted_session_mode(tmp.path(), SessionMode::Chat).unwrap();

    let cfg = load_persisted_config(tmp.path()).unwrap();
    assert_eq!(cfg.cdp_url.as_deref(), Some("http://127.0.0.1:9223"));
    assert_eq!(cfg.default_session_mode, Some(SessionMode::Chat));
    assert!(cfg.binary_path.is_some());

    assert_eq!(
        resolve_default_session_mode(None, None, tmp.path()),
        SessionMode::Chat
    );

    // 2. Env overrides config.json
    assert_eq!(
        resolve_default_session_mode(None, Some(SessionMode::Task), tmp.path()),
        SessionMode::Task
    );

    // 1. CLI overrides env and config.json
    assert_eq!(
        resolve_default_session_mode(Some(SessionMode::Chat), Some(SessionMode::Task), tmp.path()),
        SessionMode::Chat
    );

    // CLI flag parsing (`--session-mode chat` and `--session-mode=task`)
    let cmd_chat = parse_args([
        "gemini-web-acp",
        "--acp",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--session-mode",
        "chat",
    ])
    .unwrap();
    match cmd_chat {
        Command::Acp(a) => assert_eq!(a.default_session_mode, SessionMode::Chat),
        other => panic!("expected Acp, got {:?}", other),
    }

    let cmd_doc = parse_args([
        "gemini-web-acp",
        "doctor",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--session-mode=task",
    ])
    .unwrap();
    match cmd_doc {
        Command::Doctor(d) => assert_eq!(d.default_session_mode, SessionMode::Task),
        other => panic!("expected Doctor, got {:?}", other),
    }

    assert!(SessionMode::parse("invalid").is_err());
}

#[test]
fn sessions_json_backward_compatibility_defaults_missing_session_mode_to_task() {
    let tmp = TempDir::new().unwrap();
    let legacy_json = r#"{
        "sessions": {
            "legacy-sess-1": {
                "session_id": "legacy-sess-1",
                "cwd": "D:\\Projects\\demo",
                "model": "neon",
                "conversation_url": "https://gemini.google.com/app/abcdef123456",
                "history": [],
                "created_at_secs": 100,
                "updated_at_secs": 200
            }
        }
    }"#;
    std::fs::write(tmp.path().join("sessions.json"), legacy_json).unwrap();

    let store = SessionStore::new(tmp.path()).unwrap();
    let rec: SessionRecord = store.load("legacy-sess-1").unwrap().unwrap();
    assert_eq!(rec.session_mode, SessionMode::Task);
    assert_eq!(
        rec.conversation_url.as_deref(),
        Some("https://gemini.google.com/app/abcdef123456")
    );
}

#[test]
fn acp_exposes_and_updates_session_mode_config_option() {
    let opts = build_config_options(ModelChoice::Neon, SessionMode::Task);
    assert_eq!(opts[0]["id"], "model");
    assert_eq!(opts[0]["currentValue"], "neon");
    assert_eq!(opts[1]["id"], "session_mode");
    assert_eq!(opts[1]["currentValue"], "task");

    let tmp = TempDir::new().unwrap();
    let mut child = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--mock",
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mock acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": 1 } }),
    );
    let _ = read_until_id(&mut stdout, 1);

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": { "cwd": tmp.path().to_string_lossy() } }),
    );
    let new_resp = read_until_id(&mut stdout, 2);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();
    assert_eq!(new_resp["result"]["configOptions"][1]["id"], "session_mode");
    assert_eq!(
        new_resp["result"]["configOptions"][1]["currentValue"],
        "task"
    );

    // Switch session_mode to chat via session/set_config_option
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/set_config_option",
            "params": { "sessionId": sid, "configId": "session_mode", "value": "chat" }
        }),
    );
    let set_resp = read_until_id(&mut stdout, 3);
    assert_eq!(
        set_resp["result"]["configOptions"][1]["currentValue"],
        "chat"
    );

    // Verify session/load preserves updated session_mode
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/load",
            "params": { "sessionId": sid }
        }),
    );
    let load_resp = read_until_id(&mut stdout, 4);
    assert_eq!(
        load_resp["result"]["configOptions"][1]["currentValue"],
        "chat"
    );

    // Invalid session_mode value returns JSON-RPC -32602
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/set_config_option",
            "params": { "sessionId": sid, "configId": "session_mode", "value": "bogus" }
        }),
    );
    let err_resp = read_until_id(&mut stdout, 5);
    assert_eq!(err_resp["error"]["code"], -32602);

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn task_mode_selectors_and_dom_completion_state_machine() {
    let selectors = SelectorsConfig::embedded_default().unwrap();
    assert!(!selectors.session_mode_tabs.is_empty());
    assert!(selectors
        .session_mode_aliases
        .get("task")
        .unwrap()
        .iter()
        .any(|a| a == "task"));
    assert!(selectors
        .session_mode_aliases
        .get("chat")
        .unwrap()
        .iter()
        .any(|a| a == "chat"));

    // Simulate live Task mode DOM lifecycle: pending thinking -> settled response with action bar
    let mut machine = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let thinking_snap = DomSnapshot {
        url: "https://gemini.google.com/app".to_string(),
        auth_blocked: None,
        is_generating: true,
        completion_confirmed: Some(false),
        turn_id: None,
        thought_heading: Some("Thinking it through…".to_string()),
        thought_items: vec!["Inspecting workspace via Bridge".to_string()],
        thought_complete: false,
        response_html: String::new(),
        response_blocks_html: vec![],
        active_confirmation_card: None,
        ..Default::default()
    };
    match machine.step(&thinking_snap) {
        StepOutcome::Continue(events) => {
            assert!(events
                .iter()
                .any(|e| matches!(e, CaptureEvent::ThoughtChunk(_))));
        }
        other => panic!("expected Continue during Task thinking, got {:?}", other),
    }

    let settled_snap = DomSnapshot {
        url: "https://gemini.google.com/app/c7b0185fecff09fe".to_string(),
        auth_blocked: None,
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("r_task_001".to_string()),
        thought_heading: None,
        thought_items: vec![],
        thought_complete: true,
        response_html: "<div data-inline-copy-host=\"\"><p><span>TASK_DOM_OK</span></p></div>"
            .to_string(),
        response_blocks_html: vec![
            "<p><span>TASK_DOM_OK</span></p>".to_string(),
        ],
        active_confirmation_card: None,
        ..Default::default()
    };
    let mut final_md = None;
    for _ in 0..DEFAULT_STABLE_POLLS {
        if let StepOutcome::Done { full_markdown, .. } = machine.step(&settled_snap) {
            final_md = Some(full_markdown);
            break;
        }
    }
    assert_eq!(final_md.as_deref(), Some("TASK_DOM_OK"));
}
