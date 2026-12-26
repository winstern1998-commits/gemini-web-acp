use gemini_web_acp::workspace_context::{
    OrcaHostEnv, WorkspaceContextDefaults, WorkspaceContextRule, WorkspaceContextsConfig,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

fn sample_handoff_config() -> WorkspaceContextsConfig {
    let raw = r#"{
        "default": {
            "bridge_node": "DESKTOP-ULIO8G8-win",
            "per_turn_prefix": "@Http Only Sandbox Bridge",
            "inject_orca_host_env": true,
            "include_cwd": true,
            "first_turn_prefix": null
        },
        "rules": [
            {
                "path": "D:\\Projects\\remote-worker",
                "bridge_node": "remote-npu-node-01",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "first_turn_prefix": "[Project: remote-worker] NPU workspace on {bridge_node} at {cwd}."
            },
            {
                "path": "D:\\Other\\notes_vault",
                "per_turn_prefix": "",
                "inject_orca_host_env": false
            }
        ]
    }"#;
    serde_json::from_str(raw).expect("parse handoff config")
}

#[test]
fn first_turn_and_second_turn_prompt_composition_order_and_env_whitelist() {
    let cfg = sample_handoff_config();
    let mut env_map = HashMap::new();
    env_map.insert("ORCA_AGENT_SESSION_ID", "sess-12345");
    env_map.insert("ORCA_CHAT_SCRATCH_DIR", r"C:\Users\Lee\scratch\abc");
    env_map.insert("ORCA_CLI_COMMAND", r"D:\Applications\orca\orca.exe");
    env_map.insert("ORCA_STRUCTURED_SESSION", "1");
    // Sensitive variables that MUST NEVER be read or injected
    env_map.insert("ORCA_AGENT_SESSION_SPAWN_TOKEN", "SUPER_SECRET_SPAWN_TOKEN");
    env_map.insert("OPENAI_API_KEY", "sk-secret-do-not-leak");
    env_map.insert("ORCA_USER_DATA_PATH", r"C:\Users\Lee\AppData\Roaming\orca");

    let orca_env = OrcaHostEnv::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(orca_env.agent_session_id.as_deref(), Some("sess-12345"));
    assert_eq!(
        orca_env.chat_scratch_dir.as_deref(),
        Some(r"C:\Users\Lee\scratch\abc")
    );
    assert_eq!(
        orca_env.cli_command.as_deref(),
        Some(r"D:\Applications\orca\orca.exe")
    );
    assert!(orca_env.structured_session);

    // 1. First turn on unmatched cwd falls back to `default`
    let t1 = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "我在哪个项目，当前目录有哪些文件？",
        true,
        false,
        &orca_env,
    );
    assert!(t1.injected_per_turn_prefix);
    assert!(t1.injected_first_turn_context);

    let pos_bridge = t1
        .effective_text
        .find("@Http Only Sandbox Bridge")
        .expect("per_turn_prefix present");
    let pos_host = t1
        .effective_text
        .find("## Orca host environment")
        .expect("host env block present");
    let pos_user = t1
        .effective_text
        .find("我在哪个项目，当前目录有哪些文件？")
        .expect("user prompt present");
    assert_eq!(pos_bridge, 0, "per_turn_prefix must be at top");
    assert!(
        pos_bridge < pos_host && pos_host < pos_user,
        "expected order: per_turn_prefix < host_env < user_prompt, got:\n{}",
        t1.effective_text
    );
    assert!(t1.effective_text.contains("DESKTOP-ULIO8G8-win"));
    assert!(t1
        .effective_text
        .contains(r"- Workspace CWD: D:\Other\projects\gemini-web-acp"));
    assert!(t1.effective_text.contains("- Orca session ID: sess-12345"));
    assert!(t1
        .effective_text
        .contains(r"- Orca scratch dir: C:\Users\Lee\scratch\abc"));
    assert!(t1
        .effective_text
        .contains(r"- Orca CLI: D:\Applications\orca\orca.exe"));
    // Strict security boundary assertions
    assert!(!t1.effective_text.contains("SUPER_SECRET_SPAWN_TOKEN"));
    assert!(!t1.effective_text.contains("sk-secret-do-not-leak"));
    assert!(!t1.effective_text.contains("AppData\\Roaming\\orca"));

    // 2. Second turn on same session: ONLY per_turn_prefix, NO Orca host env
    let t2 = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "继续读取 Cargo.toml",
        false,
        false,
        &orca_env,
    );
    assert!(t2.injected_per_turn_prefix);
    assert!(!t2.injected_first_turn_context);
    assert_eq!(
        t2.effective_text,
        "@Http Only Sandbox Bridge\n\n继续读取 Cargo.toml"
    );
}

#[test]
fn deduplication_slash_command_and_image_only_boundaries() {
    let cfg = sample_handoff_config();
    let orca_env = OrcaHostEnv::default();

    // 3. Deduplication: user already typed @Http Only Sandbox Bridge
    let dup = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "@Http Only Sandbox Bridge 列出所有在线节点",
        false,
        false,
        &orca_env,
    );
    assert!(!dup.injected_per_turn_prefix);
    assert_eq!(
        dup.effective_text,
        "@Http Only Sandbox Bridge 列出所有在线节点"
    );
    assert_eq!(
        dup.effective_text
            .matches("@Http Only Sandbox Bridge")
            .count(),
        1
    );

    // Case-insensitive deduplication on first turn still injects host context without double prefix
    let dup_t1 = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "请用 @http only sandbox bridge 看一下 README.md",
        true,
        false,
        &orca_env,
    );
    assert!(!dup_t1.injected_per_turn_prefix);
    assert!(dup_t1.injected_first_turn_context);
    assert!(dup_t1
        .effective_text
        .starts_with("## Orca host environment"));

    // 4. Slash command skips BOTH per_turn_prefix and first_turn host context
    let slash = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "  /help",
        true,
        false,
        &orca_env,
    );
    assert!(!slash.injected_per_turn_prefix);
    assert!(!slash.injected_first_turn_context);
    assert_eq!(slash.effective_text, "  /help");

    // 5. Image-only message (empty text + images): no stray text injected
    let img_only = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "   ",
        true,
        true,
        &orca_env,
    );
    assert!(!img_only.injected_per_turn_prefix);
    assert!(!img_only.injected_first_turn_context);
    assert_eq!(img_only.effective_text, "   ");
}

#[test]
fn default_fallback_path_override_wildcard_and_env_baselines() {
    let cfg = sample_handoff_config();
    let orca_env = OrcaHostEnv::default();

    // Path override (remote-worker) overrides bridge_node + adds templated first_turn_prefix while inheriting inject_orca_host_env=true
    let remote = cfg.compose_prompt(
        r"d:/projects/remote-worker/scripts",
        "检查算子性能",
        true,
        false,
        &orca_env,
    );
    assert!(remote
        .effective_text
        .starts_with("@Http Only Sandbox Bridge\n\n## Orca host environment"));
    assert!(remote
        .effective_text
        .contains("on node `remote-npu-node-01`"));
    assert!(remote.effective_text.contains(
        "[Project: remote-worker] NPU workspace on remote-npu-node-01 at d:/projects/remote-worker/scripts."
    ));
    assert!(!remote.effective_text.contains("DESKTOP-ULIO8G8-win"));

    // Empty string override disables per_turn_prefix & inject_orca_host_env=false disables host block
    let notes = cfg.compose_prompt(
        r"D:\Other\notes_vault\daily",
        "总结今天的读书笔记",
        true,
        false,
        &orca_env,
    );
    assert!(!notes.injected_per_turn_prefix);
    assert!(!notes.injected_first_turn_context);
    assert_eq!(notes.effective_text, "总结今天的读书笔记");

    // Wildcard "*" rule acts as fallback lower priority than concrete path rules
    let wildcard_cfg = WorkspaceContextsConfig {
        default: Some(WorkspaceContextDefaults {
            bridge_node: Some("default-node".to_string()),
            per_turn_prefix: Some("@DefaultBridge".to_string()),
            inject_orca_host_env: Some(true),
            ..Default::default()
        }),
        rules: vec![
            WorkspaceContextRule {
                path: "*".to_string(),
                bridge_node: Some("wildcard-node".to_string()),
                ..Default::default()
            },
            WorkspaceContextRule {
                path: r"D:\Specific".to_string(),
                bridge_node: Some("specific-node".to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert_eq!(
        wildcard_cfg
            .resolve_for_cwd(r"D:\Anywhere")
            .unwrap()
            .bridge_node
            .as_deref(),
        Some("wildcard-node")
    );
    assert_eq!(
        wildcard_cfg
            .resolve_for_cwd(r"D:\Specific\sub")
            .unwrap()
            .bridge_node
            .as_deref(),
        Some("specific-node")
    );

    // Env baseline works even when workspace-contexts.json does not exist
    let tmp = TempDir::new().unwrap();
    let (env_cfg, src) = WorkspaceContextsConfig::load_with_env_defaults(
        true,
        None,
        tmp.path(),
        Some("ENV-NODE-01"),
        None,
    )
    .unwrap()
    .expect("expected env defaults");
    assert_eq!(src, "environment defaults");
    let resolved = env_cfg.resolve_for_cwd(r"D:\AnyRepo").unwrap();
    assert_eq!(resolved.bridge_node.as_deref(), Some("ENV-NODE-01"));
    assert_eq!(
        resolved.per_turn_prefix.as_deref(),
        Some("@Http Only Sandbox Bridge")
    );
    assert!(resolved.inject_orca_host_env);

    // Global kill switch (--no-workspace-context) disables env baselines too
    assert!(WorkspaceContextsConfig::load_with_env_defaults(
        false,
        None,
        tmp.path(),
        Some("ENV-NODE-01"),
        Some("@Http Only Sandbox Bridge"),
    )
    .unwrap()
    .is_none());
}

#[test]
fn backward_compatible_with_legacy_v03_json_object_and_bare_array() {
    let legacy_obj: WorkspaceContextsConfig = serde_json::from_str(
        r#"{
            "rules": [
                {
                    "path": "D:\\Legacy\\Repo",
                    "prefix": "Legacy prefix for {cwd}",
                    "include_cwd": true
                }
            ]
        }"#,
    )
    .expect("parse legacy object");
    let orca_env = OrcaHostEnv::default();
    let composed = legacy_obj.compose_prompt(r"D:\Legacy\Repo\src", "hello", true, false, &orca_env);
    assert!(!composed.injected_per_turn_prefix);
    assert!(composed.injected_first_turn_context);
    assert_eq!(
        composed.effective_text,
        "Legacy prefix for D:\\Legacy\\Repo\\src\n[Workspace CWD: D:\\Legacy\\Repo\\src]\n\nhello"
    );
    // Unmatched cwd in legacy config remains strict NO-OP
    let unmatched = legacy_obj.compose_prompt(r"D:\Other", "hello", true, false, &orca_env);
    assert_eq!(unmatched.effective_text, "hello");
    assert!(!unmatched.injected_first_turn_context);
    assert!(!unmatched.injected_per_turn_prefix);

    // Bare array via load()
    let tmp = TempDir::new().unwrap();
    let arr_path = tmp.path().join("workspace-contexts.json");
    std::fs::write(
        &arr_path,
        r#"[{ "path": "C:/Old", "prefix": "Old array rule", "include_cwd": false }]"#,
    )
    .unwrap();
    let (loaded, _) = WorkspaceContextsConfig::load(true, None, tmp.path())
        .unwrap()
        .expect("load legacy array");
    let c = loaded.compose_prompt(r"C:\Old\pkg", "hi", true, false, &orca_env);
    assert_eq!(c.effective_text, "Old array rule\n\nhi");
}

#[test]
fn mock_acp_end_to_end_verifies_bridge_injection_history_cleanliness_and_secret_isolation() {
    let tmp = TempDir::new().unwrap();
    let wc_path = tmp.path().join("workspace-contexts.json");
    std::fs::write(
        &wc_path,
        r#"{
            "default": {
                "bridge_node": "DESKTOP-ULIO8G8-win",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "include_cwd": true
            },
            "rules": [
                {
                    "path": "D:\\Other\\notes_vault",
                    "per_turn_prefix": "",
                    "inject_orca_host_env": false
                }
            ]
        }"#,
    )
    .unwrap();

    let mut child = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--mock",
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
        .env("ORCA_AGENT_SESSION_ID", "orca-sess-e2e-01")
        .env("ORCA_CHAT_SCRATCH_DIR", r"C:\Temp\orca-scratch")
        .env("ORCA_CLI_COMMAND", r"D:\Applications\orca\orca.exe")
        .env("ORCA_STRUCTURED_SESSION", "1")
        .env("ORCA_AGENT_SESSION_SPAWN_TOKEN", "TOP_SECRET_TOKEN_999")
        .env("OPENAI_API_KEY", "sk-live-secret-key-888")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mock acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let send_and_collect =
        |stdin: &mut std::process::ChildStdin,
         reader: &mut BufReader<std::process::ChildStdout>,
         req: Value,
         expected_id: i64|
         -> (Value, Vec<Value>) {
            writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
            stdin.flush().unwrap();
            let mut notifs = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "unexpected EOF waiting for id {}", expected_id);
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                if msg.get("id").and_then(|v| v.as_i64()) == Some(expected_id) {
                    return (msg, notifs);
                }
                notifs.push(msg);
            }
        };

    let collect_agent_text = |notifs: &[Value]| -> String {
        notifs
            .iter()
            .filter(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|n| n["params"]["update"]["content"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    };

    // Session 1: default fallback cwd
    let (new_resp, _) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"D:\\Other\\projects\\gemini-web-acp"}}),
        1,
    );
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // Turn 1: full injection (@Http Only Sandbox Bridge -> ## Orca host environment -> user prompt), NO secrets
    let (t1_resp, t1_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"我在哪个项目？"}]}}),
        2,
    );
    assert_eq!(t1_resp["result"]["stopReason"], "end_turn");
    let t1_text = collect_agent_text(&t1_notifs);
    let idx_bridge = t1_text.find("@Http Only Sandbox Bridge").expect("t1 bridge");
    let idx_host = t1_text.find("## Orca host environment").expect("t1 host env");
    let idx_user = t1_text.find("我在哪个项目？").expect("t1 user text");
    assert!(idx_bridge < idx_host && idx_host < idx_user);
    assert!(t1_text.contains("DESKTOP-ULIO8G8-win"));
    assert!(t1_text.contains("orca-sess-e2e-01"));
    assert!(t1_text.contains(r"C:\Temp\orca-scratch"));
    assert!(t1_text.contains(r"D:\Applications\orca\orca.exe"));
    assert!(!t1_text.contains("TOP_SECRET_TOKEN_999"));
    assert!(!t1_text.contains("sk-live-secret-key-888"));

    // Turn 2: lightweight per_turn_prefix ONLY (no duplicate ## Orca host environment)
    let (t2_resp, t2_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"读一下 README.md"}]}}),
        3,
    );
    assert_eq!(t2_resp["result"]["stopReason"], "end_turn");
    let t2_text = collect_agent_text(&t2_notifs);
    assert!(t2_text.contains("@Http Only Sandbox Bridge"));
    assert!(t2_text.contains("读一下 README.md"));
    assert!(!t2_text.contains("## Orca host environment"));

    // Turn 3: slash command skips injection completely
    let (t3_resp, t3_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"/help"}]}}),
        4,
    );
    assert_eq!(t3_resp["result"]["stopReason"], "end_turn");
    let t3_text = collect_agent_text(&t3_notifs);
    assert!(t3_text.contains("/help"));
    assert!(!t3_text.contains("@Http Only Sandbox Bridge"));
    assert!(!t3_text.contains("## Orca host environment"));

    // Replay via session/load: user_message_chunk MUST contain ONLY original user text (zero pollution)
    let (_, load_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":5,"method":"session/load","params":{"sessionId":sid}}),
        5,
    );
    let replayed_users: Vec<String> = load_notifs
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .filter_map(|n| n["params"]["update"]["content"]["text"].as_str().map(|s| s.to_string()))
        .collect();
    assert_eq!(
        replayed_users,
        vec![
            "我在哪个项目？".to_string(),
            "读一下 README.md".to_string(),
            "/help".to_string(),
        ],
        "session/load replayed user messages must NEVER contain injected prefixes"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    // Also inspect persisted sessions.json directly on disk
    let sessions_raw = std::fs::read_to_string(tmp.path().join("sessions.json")).unwrap();
    let sessions_val: Value = serde_json::from_str(&sessions_raw).unwrap();
    let history = sessions_val["sessions"][&sid]["history"].as_array().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0]["user"], "我在哪个项目？");
    assert_eq!(history[1]["user"], "读一下 README.md");
    assert_eq!(history[2]["user"], "/help");
    assert_eq!(sessions_val["sessions"][&sid]["context_injected"], true);
}

#[test]
fn cancelled_first_turn_does_not_mark_context_injected_and_retry_still_injects() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("workspace-contexts.json"),
        r#"{
            "default": {
                "bridge_node": "DESKTOP-ULIO8G8-win",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "include_cwd": true
            }
        }"#,
    )
    .unwrap();

    let mut child = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--mock",
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "150")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mock acp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let send = |stdin: &mut std::process::ChildStdin, req: &Value| {
        writeln!(stdin, "{}", serde_json::to_string(req).unwrap()).unwrap();
        stdin.flush().unwrap();
    };
    let read_line_json = |reader: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF");
        serde_json::from_str(line.trim()).unwrap()
    };

    // 1. session/new
    send(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"D:\\Other\\projects\\gemini-web-acp"}}),
    );
    let new_resp = read_line_json(&mut reader);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // 2. Start turn 1 and cancel immediately after first thought chunk
    send(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"cancelled turn"}]}}),
    );
    let first_notif = read_line_json(&mut reader);
    assert_eq!(first_notif["method"], "session/update");
    send(
        &mut stdin,
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
    );
    let cancel_resp = loop {
        let m = read_line_json(&mut reader);
        if m.get("id").and_then(|v| v.as_i64()) == Some(2) {
            break m;
        }
    };
    assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");

    // Verify context_injected is STILL false on disk
    let raw_after_cancel = std::fs::read_to_string(tmp.path().join("sessions.json")).unwrap();
    let val_after_cancel: Value = serde_json::from_str(&raw_after_cancel).unwrap();
    assert_eq!(val_after_cancel["sessions"][&sid]["context_injected"], false);

    // 3. Retry turn 1 -> must STILL inject ## Orca host environment
    send(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"retried turn"}]}}),
    );
    let mut retry_msg = String::new();
    let retry_resp = loop {
        let m = read_line_json(&mut reader);
        if m.get("id").and_then(|v| v.as_i64()) == Some(3) {
            break m;
        }
        if m["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
            if let Some(t) = m["params"]["update"]["content"]["text"].as_str() {
                retry_msg.push_str(t);
            }
        }
    };
    assert_eq!(retry_resp["result"]["stopReason"], "end_turn");
    assert!(
        retry_msg.contains("## Orca host environment"),
        "retried turn after cancel must still inject host env, got:\n{}",
        retry_msg
    );
    assert!(retry_msg.contains("retried turn"));

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn orca_bridge_session_env_injection_whitelist_bot_mode_and_unset_safety() {
    let cfg = sample_handoff_config();

    // 1. Both ORCA_AGENT_SESSION_ID and ORCA_TERMINAL_HANDLE set, plus sensitive tokens that MUST be filtered
    let mut env_map = HashMap::new();
    env_map.insert("ORCA_AGENT_SESSION_ID", "  9682bdfd-e2d3-4a8a-8d87-54634f66c068  ");
    env_map.insert("ORCA_TERMINAL_HANDLE", "term_abc123");
    env_map.insert("ORCA_CLI_COMMAND", r"D:\Applications\orca\app\resources\bin\orca.exe");
    env_map.insert("ORCA_AGENT_SESSION_SPAWN_TOKEN", "SECRET_SPAWN_TOKEN_XYZ");
    env_map.insert("ORCA_AGENT_SESSION_TOOL_TOKEN", "SECRET_TOOL_TOKEN_XYZ");
    env_map.insert("ORCA_AGENT_LAUNCH_TOKEN", "SECRET_LAUNCH_TOKEN_XYZ");
    env_map.insert("ANTHROPIC_API_KEY", "sk-ant-secret");

    let orca_env = OrcaHostEnv::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(
        orca_env.agent_session_id.as_deref(),
        Some("9682bdfd-e2d3-4a8a-8d87-54634f66c068")
    );
    assert_eq!(orca_env.terminal_handle.as_deref(), Some("term_abc123"));

    // Verify in standard worktree mode
    let worktree_t1 = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "回复协同消息",
        true,
        false,
        &orca_env,
    );
    assert!(worktree_t1.effective_text.contains(
        "- Orca session ID: 9682bdfd-e2d3-4a8a-8d87-54634f66c068 (exact env var: `ORCA_AGENT_SESSION_ID`)"
    ));
    assert!(worktree_t1.effective_text.contains(
        "- Orca terminal handle: term_abc123 (exact env var: `ORCA_TERMINAL_HANDLE`)"
    ));
    assert!(worktree_t1.effective_text.contains(
        r#"$env:ORCA_AGENT_SESSION_ID = "9682bdfd-e2d3-4a8a-8d87-54634f66c068"; $env:ORCA_TERMINAL_HANDLE = "term_abc123"; orca ..."#
    ));
    assert!(worktree_t1.effective_text.contains(
        r#"ORCA_AGENT_SESSION_ID="9682bdfd-e2d3-4a8a-8d87-54634f66c068" ORCA_TERMINAL_HANDLE="term_abc123" orca ..."#
    ));
    assert!(worktree_t1.effective_text.contains("NOT `ORCA_SESSION_ID`"));
    assert!(worktree_t1
        .effective_text
        .contains("NEVER persist it globally"));
    assert!(!worktree_t1.effective_text.contains("SECRET_SPAWN_TOKEN_XYZ"));
    assert!(!worktree_t1.effective_text.contains("SECRET_TOOL_TOKEN_XYZ"));
    assert!(!worktree_t1.effective_text.contains("SECRET_LAUNCH_TOKEN_XYZ"));
    assert!(!worktree_t1.effective_text.contains("sk-ant-secret"));

    // 2. Bot workspace with ONLY ORCA_AGENT_SESSION_ID (no ORCA_TERMINAL_HANDLE)
    let mut bot_env_map = HashMap::new();
    bot_env_map.insert("ORCA_AGENT_SESSION_ID", "c878d82e-133d-4734-8a6e-0c60136f231e");
    bot_env_map.insert("ORCA_AGENT_SESSION_SPAWN_TOKEN", "BOT_SECRET_TOKEN");
    let bot_orca_env = OrcaHostEnv::from_lookup(|k| bot_env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(bot_orca_env.terminal_handle, None);

    let bot_t1 = cfg.compose_prompt(
        r"C:\Users\Lee\.orca\bots\siying-assistant",
        "回复协作方",
        true,
        false,
        &bot_orca_env,
    );
    assert!(bot_t1.effective_text.contains("**Orca Bot**"));
    assert!(bot_t1.effective_text.contains(
        "- Orca session ID: c878d82e-133d-4734-8a6e-0c60136f231e (exact env var: `ORCA_AGENT_SESSION_ID`)"
    ));
    assert!(bot_t1.effective_text.contains(
        r#"$env:ORCA_AGENT_SESSION_ID = "c878d82e-133d-4734-8a6e-0c60136f231e"; orca ..."#
    ));
    assert!(bot_t1.effective_text.contains(
        r#"ORCA_AGENT_SESSION_ID="c878d82e-133d-4734-8a6e-0c60136f231e" orca ..."#
    ));
    assert!(!bot_t1.effective_text.contains("ORCA_TERMINAL_HANDLE"));
    assert!(!bot_t1.effective_text.contains("BOT_SECRET_TOKEN"));

    // 3. Unset or whitespace-only ORCA_AGENT_SESSION_ID / ORCA_TERMINAL_HANDLE emits NO empty values or misleading guidance
    let mut empty_env_map = HashMap::new();
    empty_env_map.insert("ORCA_AGENT_SESSION_ID", "   ");
    empty_env_map.insert("ORCA_TERMINAL_HANDLE", "");
    empty_env_map.insert("ORCA_CLI_COMMAND", r"D:\Applications\orca\orca.exe");
    let empty_orca_env =
        OrcaHostEnv::from_lookup(|k| empty_env_map.get(k).map(|v| (*v).to_string()));
    assert_eq!(empty_orca_env.agent_session_id, None);
    assert_eq!(empty_orca_env.terminal_handle, None);

    let unset_t1 = cfg.compose_prompt(
        r"D:\Other\projects\gemini-web-acp",
        "普通提问",
        true,
        false,
        &empty_orca_env,
    );
    assert!(!unset_t1.effective_text.contains("- Orca session ID:"));
    assert!(!unset_t1.effective_text.contains("- Orca terminal handle:"));
    assert!(!unset_t1.effective_text.contains("Orca CLI env via Bridge"));
    assert!(!unset_t1.effective_text.contains("ORCA_AGENT_SESSION_ID"));
    assert!(unset_t1
        .effective_text
        .contains(r"- Orca CLI: D:\Applications\orca\orca.exe"));
}