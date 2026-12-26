use gemini_web_acp::acp::{
    map_gemini_error_to_rpc, ACP_AUTH_REQUIRED_ERROR, ACP_TRANSPORT_ERROR, JSONRPC_INTERNAL_ERROR,
};
use gemini_web_acp::cli::{help_text, parse_args, Command};
use gemini_web_acp::config::{
    load_persisted_config, resolve_turn_idle_timeout_secs, resolve_turn_timeout_secs,
    DEFAULT_TURN_IDLE_TIMEOUT_SECS, DEFAULT_TURN_TIMEOUT_SECS,
};
use gemini_web_acp::gemini_web::{
    auth_required_error, GeminiError, TurnTimeoutKind, TurnTimeoutTracker,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command as StdCommand, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

fn send_json(stdin: &mut ChildStdin, val: &Value) {
    writeln!(stdin, "{}", serde_json::to_string(val).unwrap()).unwrap();
    stdin.flush().unwrap();
}

fn read_until_id(stdout: &mut BufReader<ChildStdout>, target_id: u64) -> Value {
    loop {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "unexpected EOF waiting for id={}", target_id);
        let v: Value = serde_json::from_str(line.trim()).expect("valid JSON-RPC line");
        if v.get("id").and_then(|x| x.as_u64()) == Some(target_id) {
            return v;
        }
    }
}

#[test]
fn gemini_error_mapping_uses_32603_for_internal_and_32000_for_auth_required() {
    // Internal errors (including turn timeouts) MUST map to standard JSON-RPC -32603, NEVER -32000
    let timeout_msg = "Timed out after 600s with no new progress from Gemini Web".to_string();
    let (code, msg, data) = map_gemini_error_to_rpc(
        GeminiError::Internal(timeout_msg.clone()),
        "http://127.0.0.1:9222",
    )
    .expect("Internal maps to RPC error");
    assert_eq!(code, JSONRPC_INTERNAL_ERROR);
    assert_eq!(code, -32603);
    assert_ne!(code, -32000, "Internal error must never use ACP AUTH_REQUIRED -32000");
    assert_eq!(msg, timeout_msg);
    assert!(data.is_none());

    // Genuine AuthRequired MUST map to ACP v1 -32000 with structured auth_required data
    let auth_err = auth_required_error(
        "https://accounts.google.com/v3/signin",
        "Redirected to authentication URL: accounts.google.com",
    );
    let (auth_code, auth_msg, auth_data) =
        map_gemini_error_to_rpc(auth_err, "http://127.0.0.1:9222")
            .expect("AuthRequired maps to RPC error");
    assert_eq!(auth_code, ACP_AUTH_REQUIRED_ERROR);
    assert_eq!(auth_code, -32000);
    assert!(auth_msg.contains("accounts.google.com"));
    let auth_data = auth_data.expect("AuthRequired must include structured data");
    assert_eq!(auth_data["kind"], "auth_required");
    assert_eq!(auth_data["url"], "https://accounts.google.com/v3/signin");
    assert_eq!(
        auth_data["reason"],
        "Redirected to authentication URL: accounts.google.com"
    );

    // Transport errors MUST NOT map to -32000
    let (tr_code, tr_msg, tr_data) = map_gemini_error_to_rpc(
        GeminiError::Transport("CDP unreachable".to_string()),
        "http://127.0.0.1:9223",
    )
    .expect("Transport maps to RPC error");
    assert_eq!(tr_code, ACP_TRANSPORT_ERROR);
    assert_eq!(tr_code, -32002);
    assert_ne!(tr_code, -32000);
    assert_eq!(tr_msg, "CDP unreachable");
    let tr_data = tr_data.expect("Transport must include structured data");
    assert_eq!(tr_data["kind"], "cdp_unreachable");
    assert_eq!(tr_data["cdpUrl"], "http://127.0.0.1:9223");

    // Cancelled is not a JSON-RPC error
    assert!(map_gemini_error_to_rpc(GeminiError::Cancelled, "http://127.0.0.1:9222").is_none());
}

#[test]
fn acp_stdio_wire_returns_32603_on_timeout_and_32000_on_auth_required() {
    let tmp = TempDir::new().unwrap();
    let mut child = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--mock",
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mock acp server");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": "." } }),
    );
    let new_resp = read_until_id(&mut stdout, 1);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // 1. Timeout / Internal error -> -32603 (NOT -32000)
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "[mock-timeout] run long build" }]
            }
        }),
    );
    let timeout_resp = read_until_id(&mut stdout, 2);
    assert_eq!(timeout_resp["error"]["code"], -32603);
    assert!(
        timeout_resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Timed out"),
        "expected timeout message, got: {:?}",
        timeout_resp
    );

    // 2. Genuine AuthRequired -> ACP v1 -32000 with kind: "auth_required"
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "[mock-auth-required] check login" }]
            }
        }),
    );
    let auth_resp = read_until_id(&mut stdout, 3);
    assert_eq!(auth_resp["error"]["code"], -32000);
    assert_eq!(auth_resp["error"]["data"]["kind"], "auth_required");
    assert_eq!(
        auth_resp["error"]["data"]["url"],
        "https://accounts.google.com/v3/signin"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn timeout_config_cli_precedence_and_backward_compatibility() {
    assert_eq!(DEFAULT_TURN_TIMEOUT_SECS, 3600);
    assert_eq!(DEFAULT_TURN_IDLE_TIMEOUT_SECS, 600);

    let tmp = TempDir::new().unwrap();

    // Legacy config.json without timeout fields loads cleanly and falls back to 3600 / 600
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"cdp_url": "http://127.0.0.1:9222", "max_open_tabs": 6}"#,
    )
    .unwrap();
    let legacy_cfg = load_persisted_config(tmp.path()).expect("legacy config.json should parse");
    assert_eq!(legacy_cfg.turn_timeout_secs, None);
    assert_eq!(legacy_cfg.turn_idle_timeout_secs, None);
    assert_eq!(resolve_turn_timeout_secs(None, None, tmp.path()), 3600);
    assert_eq!(resolve_turn_idle_timeout_secs(None, None, tmp.path()), 600);

    // config.json values override defaults
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"turn_timeout_secs": 5400, "turn_idle_timeout_secs": 420}"#,
    )
    .unwrap();
    assert_eq!(resolve_turn_timeout_secs(None, None, tmp.path()), 5400);
    assert_eq!(resolve_turn_idle_timeout_secs(None, None, tmp.path()), 420);

    // Env overrides config.json
    assert_eq!(
        resolve_turn_timeout_secs(None, Some(7200), tmp.path()),
        7200
    );
    assert_eq!(
        resolve_turn_idle_timeout_secs(None, Some(300), tmp.path()),
        300
    );
    // Env 0 disables idle timeout (must NOT fall back to config.json)
    assert_eq!(resolve_turn_idle_timeout_secs(None, Some(0), tmp.path()), 0);

    // CLI overrides env and config.json
    assert_eq!(
        resolve_turn_timeout_secs(Some(1800), Some(7200), tmp.path()),
        1800
    );
    assert_eq!(
        resolve_turn_idle_timeout_secs(Some(0), Some(300), tmp.path()),
        0
    );
    assert_eq!(
        resolve_turn_idle_timeout_secs(Some(90), Some(300), tmp.path()),
        90
    );

    // CLI flag parsing (--turn-timeout-secs & --turn-idle-timeout-secs, both space and '=' forms)
    let cmd_acp = parse_args([
        "gemini-web-acp",
        "--acp",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--turn-timeout-secs",
        "4800",
        "--turn-idle-timeout-secs=0",
    ])
    .unwrap();
    match cmd_acp {
        Command::Acp(a) => {
            assert_eq!(a.turn_timeout_secs, 4800);
            assert_eq!(a.turn_idle_timeout_secs, 0);
        }
        other => panic!("expected Acp, got {:?}", other),
    }

    let cmd_doc = parse_args([
        "gemini-web-acp",
        "doctor",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--turn-timeout-secs=3000",
        "--turn-idle-timeout-secs",
        "450",
    ])
    .unwrap();
    match cmd_doc {
        Command::Doctor(d) => {
            assert_eq!(d.turn_timeout_secs, 3000);
            assert_eq!(d.turn_idle_timeout_secs, 450);
        }
        other => panic!("expected Doctor, got {:?}", other),
    }

    // Invalid flag values rejected
    assert!(parse_args(["gemini-web-acp", "--acp", "--turn-timeout-secs", "0"]).is_err());
    assert!(parse_args(["gemini-web-acp", "--acp", "--turn-idle-timeout-secs", "abc"]).is_err());

    // Help text advertises new defaults
    let help = help_text();
    assert!(help.contains("default: 3600"));
    assert!(help.contains("--turn-idle-timeout-secs"));
    assert!(help.contains("default: 600"));
}

#[test]
fn activity_timeout_tracker_resets_on_progress_and_enforces_idle_and_hard_caps() {
    let t0 = Instant::now();
    let mut tracker = TurnTimeoutTracker::new(t0, 3600, 600);

    // 1. Progress at 500s, 1000s, 1500s keeps turn alive well past the 600s idle window
    assert_eq!(tracker.check_expired(t0 + Duration::from_secs(500)), None);
    tracker.record_activity(t0 + Duration::from_secs(500));

    assert_eq!(tracker.check_expired(t0 + Duration::from_secs(1000)), None);
    tracker.record_activity(t0 + Duration::from_secs(1000));

    assert_eq!(tracker.check_expired(t0 + Duration::from_secs(1500)), None);
    tracker.record_activity(t0 + Duration::from_secs(1500));

    // 2. No new progress for 599s -> still alive; at 600s -> Idle timeout triggers
    assert_eq!(tracker.check_expired(t0 + Duration::from_secs(2099)), None);
    let idle_expired = tracker.check_expired(t0 + Duration::from_secs(2100));
    assert_eq!(
        idle_expired,
        Some(TurnTimeoutKind::Idle {
            idle_timeout_secs: 600
        })
    );
    assert_eq!(
        idle_expired.unwrap().to_error_message(),
        "Timed out after 600s with no new progress from Gemini Web"
    );

    // 3. Continuous activity still hits the hard total cap at 3600s
    let mut active_tracker = TurnTimeoutTracker::new(t0, 3600, 600);
    for step in (300..3600).step_by(300) {
        let now = t0 + Duration::from_secs(step);
        assert_eq!(active_tracker.check_expired(now), None);
        active_tracker.record_activity(now);
    }
    let total_expired = active_tracker.check_expired(t0 + Duration::from_secs(3600));
    assert_eq!(
        total_expired,
        Some(TurnTimeoutKind::Total {
            total_timeout_secs: 3600
        })
    );
    assert_eq!(
        total_expired.unwrap().to_error_message(),
        "Timed out after 3600s total waiting for Gemini Web response"
    );

    // 4. Waiting on user permission extends hard total cap AND resets idle clock
    let mut perm_tracker = TurnTimeoutTracker::new(t0, 3600, 600);
    perm_tracker.record_user_wait(Duration::from_secs(900), t0 + Duration::from_secs(900));
    // Immediately after returning from a 900s user permission wait, neither idle nor total expired
    assert_eq!(
        perm_tracker.check_expired(t0 + Duration::from_secs(901)),
        None
    );
    // Hard deadline was extended to 3600 + 900 = 4500s
    perm_tracker.record_activity(t0 + Duration::from_secs(4100));
    assert_eq!(
        perm_tracker.check_expired(t0 + Duration::from_secs(4499)),
        None
    );
    assert_eq!(
        perm_tracker.check_expired(t0 + Duration::from_secs(4500)),
        Some(TurnTimeoutKind::Total {
            total_timeout_secs: 3600
        })
    );

    // 5. idle_timeout_secs = 0 disables idle timeout while preserving hard total cap
    let no_idle = TurnTimeoutTracker::new(t0, 3600, 0);
    assert_eq!(no_idle.check_expired(t0 + Duration::from_secs(2000)), None);
    assert_eq!(
        no_idle.check_expired(t0 + Duration::from_secs(3600)),
        Some(TurnTimeoutKind::Total {
            total_timeout_secs: 3600
        })
    );
}
