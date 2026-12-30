use gemini_web_acp::workspace_context::{
    read_workspace_gemini_md, OrcaHostEnv, WorkspaceContextsConfig, DEFAULT_MAX_GEMINI_MD_BYTES,
    GEMINI_MD_SECTION_HEADING,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

#[test]
fn auto_injects_cwd_gemini_md_with_cjk_on_turn1_only_and_deduplicates() {
    let tmp = TempDir::new().unwrap();
    let bot_dir = tmp.path().join("bot-home");
    std::fs::create_dir_all(&bot_dir).unwrap();
    let gemini_md_content = "\u{feff}# Bot Instructions\r\n\r\n## SOUL.md\r\n你是 Orca 协调者助手，回答简明直接。\r\n\r\n## MEMORY.md\r\n- 偏好中文回复，避免冗余废话。\r\n";
    std::fs::write(bot_dir.join("GEMINI.md"), gemini_md_content).unwrap();

    let cfg: WorkspaceContextsConfig = serde_json::from_str(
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
    let orca_env = OrcaHostEnv::default();

    // Turn 1: injects ## Orca host environment AND ### Workspace instructions (GEMINI.md)
    let t1 = cfg.compose_prompt(&bot_dir.to_string_lossy(), "检查一下状态", true, false, &orca_env);
    assert!(t1.injected_first_turn_context);
    assert!(t1.injected_per_turn_prefix);
    assert!(t1.effective_text.contains("## Orca host environment"));
    assert!(t1.effective_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(t1.effective_text.contains("## SOUL.md"));
    assert!(t1.effective_text.contains("你是 Orca 协调者助手"));
    assert!(t1.effective_text.contains("## MEMORY.md"));
    assert!(t1.effective_text.contains("偏好中文回复"));
    assert!(!t1.effective_text.contains('\u{feff}'));
    assert!(!t1.effective_text.contains('\r'));
    assert!(t1.effective_text.ends_with("检查一下状态"));

    // Turn 2: must NOT re-inject GEMINI.md or host env
    let t2 = cfg.compose_prompt(&bot_dir.to_string_lossy(), "继续下一步", false, false, &orca_env);
    assert!(!t2.injected_first_turn_context);
    assert!(t2.injected_per_turn_prefix);
    assert!(!t2.effective_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!t2.effective_text.contains("## SOUL.md"));
    assert!(t2.effective_text.ends_with("继续下一步"));

    // Deduplication: if prompt already contains the heading, do not inject a duplicate section
    let dup_prompt = format!("{}\n\n已包含指令\n\n请继续", GEMINI_MD_SECTION_HEADING);
    let t1_dup = cfg.compose_prompt(&bot_dir.to_string_lossy(), &dup_prompt, true, false, &orca_env);
    assert_eq!(
        t1_dup.effective_text.matches(GEMINI_MD_SECTION_HEADING).count(),
        1,
        "GEMINI.md heading must not be duplicated when already present in prompt"
    );
    assert!(!t1_dup.effective_text.contains("你是 Orca 协调者助手"));
}

#[test]
fn gemini_md_is_noop_when_missing_empty_whitespace_directory_or_invalid_utf8() {
    let tmp = TempDir::new().unwrap();

    // 1. Missing GEMINI.md
    let empty_dir = tmp.path().join("no-file");
    std::fs::create_dir_all(&empty_dir).unwrap();
    assert!(read_workspace_gemini_md(&empty_dir, DEFAULT_MAX_GEMINI_MD_BYTES).is_none());

    // 2. Empty file
    let zero_dir = tmp.path().join("zero-file");
    std::fs::create_dir_all(&zero_dir).unwrap();
    std::fs::write(zero_dir.join("GEMINI.md"), "").unwrap();
    assert!(read_workspace_gemini_md(&zero_dir, DEFAULT_MAX_GEMINI_MD_BYTES).is_none());

    // 3. Whitespace + BOM only
    let ws_dir = tmp.path().join("ws-only");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("GEMINI.md"), "\u{feff}   \r\n\t  \n").unwrap();
    assert!(read_workspace_gemini_md(&ws_dir, DEFAULT_MAX_GEMINI_MD_BYTES).is_none());

    // 4. Directory named GEMINI.md (not a regular file)
    let dir_named = tmp.path().join("dir-named");
    std::fs::create_dir_all(dir_named.join("GEMINI.md")).unwrap();
    assert!(read_workspace_gemini_md(&dir_named, DEFAULT_MAX_GEMINI_MD_BYTES).is_none());

    // 5. Invalid UTF-8 binary file
    let bad_utf8 = tmp.path().join("bad-utf8");
    std::fs::create_dir_all(&bad_utf8).unwrap();
    std::fs::write(bad_utf8.join("GEMINI.md"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    assert!(read_workspace_gemini_md(&bad_utf8, DEFAULT_MAX_GEMINI_MD_BYTES).is_none());

    // Compose with default config on missing GEMINI.md stays clean
    let cfg: WorkspaceContextsConfig = serde_json::from_str(
        r#"{ "default": { "inject_orca_host_env": false } }"#,
    )
    .unwrap();
    let composed = cfg.compose_prompt(
        &empty_dir.to_string_lossy(),
        "hello",
        true,
        false,
        &OrcaHostEnv::default(),
    );
    assert_eq!(composed.effective_text, "hello");
    assert!(!composed.injected_first_turn_context);
}

#[test]
fn inject_gemini_md_opt_out_and_layer_override() {
    let tmp = TempDir::new().unwrap();
    let proj_opt_out = tmp.path().join("opt-out");
    let proj_re_enable = tmp.path().join("re-enable");
    std::fs::create_dir_all(&proj_opt_out).unwrap();
    std::fs::create_dir_all(&proj_re_enable).unwrap();
    std::fs::write(proj_opt_out.join("GEMINI.md"), "# Secret Opt-Out Rules\n").unwrap();
    std::fs::write(proj_re_enable.join("GEMINI.md"), "# Re-Enabled Rules\n").unwrap();

    // 1. Default enabled (omitted), rule opts out via `inject_gemini_md: false`
    let cfg_opt_out: WorkspaceContextsConfig = serde_json::from_value(json!({
        "default": {
            "bridge_node": "local-win",
            "inject_orca_host_env": true
        },
        "rules": [
            {
                "path": proj_opt_out.to_string_lossy(),
                "inject_gemini_md": false
            }
        ]
    }))
    .unwrap();
    let orca_env = OrcaHostEnv::default();

    let res_out = cfg_opt_out.resolve_for_cwd(&proj_opt_out.to_string_lossy()).unwrap();
    assert!(!res_out.inject_gemini_md);
    let p_out = cfg_opt_out.compose_prompt(&proj_opt_out.to_string_lossy(), "hi", true, false, &orca_env);
    assert!(p_out.effective_text.contains("## Orca host environment"));
    assert!(!p_out.effective_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!p_out.effective_text.contains("Secret Opt-Out Rules"));

    // 2. Default opts out (`inject_gemini_md: false`), specific rule re-enables (`inject_gemini_md: true`)
    let cfg_re_enable: WorkspaceContextsConfig = serde_json::from_value(json!({
        "default": {
            "inject_orca_host_env": false,
            "inject_gemini_md": false
        },
        "rules": [
            {
                "path": proj_re_enable.to_string_lossy(),
                "inject_gemini_md": true
            }
        ]
    }))
    .unwrap();

    let p_blocked = cfg_re_enable.compose_prompt(&proj_opt_out.to_string_lossy(), "hi", true, false, &orca_env);
    assert_eq!(p_blocked.effective_text, "hi");
    assert!(!p_blocked.injected_first_turn_context);

    let p_allowed = cfg_re_enable.compose_prompt(&proj_re_enable.to_string_lossy(), "hi", true, false, &orca_env);
    assert!(p_allowed.injected_first_turn_context);
    assert!(p_allowed.effective_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(p_allowed.effective_text.contains("Re-Enabled Rules"));
}

#[test]
fn gemini_md_truncates_safely_on_multibyte_utf8_and_line_boundaries() {
    let tmp = TempDir::new().unwrap();

    // 1. Single long line of 3-byte CJK + 4-byte emoji straddling every possible byte boundary
    let single_line_dir = tmp.path().join("single-line");
    std::fs::create_dir_all(&single_line_dir).unwrap();
    let cjk_and_emoji = "中🚀文测试".repeat(50); // 16 bytes * 50 = 800 bytes
    std::fs::write(single_line_dir.join("GEMINI.md"), &cjk_and_emoji).unwrap();

    for cap in [17, 18, 19, 20, 21, 64, 100] {
        let out = read_workspace_gemini_md(&single_line_dir, cap)
            .expect("truncated multi-byte GEMINI.md should return valid UTF-8");
        assert!(out.contains("GEMINI.md truncated at"), "cap={cap}, out={out}");
        assert!(out.starts_with("中🚀"));
    }

    // 2. Multi-line file exceeding 32 KiB cap cuts cleanly on a line boundary
    let big_dir = tmp.path().join("big-multiline");
    std::fs::create_dir_all(&big_dir).unwrap();
    let mut big = String::new();
    for i in 0..1200 {
        big.push_str(&format!("- 第 {:04} 条记忆：保持简洁准确并且支持多字节字符 🚀\n", i));
    }
    assert!(big.len() > DEFAULT_MAX_GEMINI_MD_BYTES);
    std::fs::write(big_dir.join("GEMINI.md"), &big).unwrap();

    let truncated = read_workspace_gemini_md(&big_dir, DEFAULT_MAX_GEMINI_MD_BYTES)
        .expect("32 KiB capped GEMINI.md");
    assert!(truncated.contains("第 0000 条记忆"));
    assert!(!truncated.contains("第 1199 条记忆"));
    assert!(truncated.contains("[GEMINI.md truncated at 32768 bytes limit"));
    // Verify the line immediately before the truncation note is intact (ends with 🚀)
    let before_note = truncated
        .split("\n\n[GEMINI.md truncated")
        .next()
        .unwrap();
    assert!(
        before_note.ends_with("🚀"),
        "expected clean line-boundary cut ending with 🚀, got tail: {:?}",
        &before_note[before_note.len().saturating_sub(40)..]
    );
}

#[test]
fn acp_tool_free_skips_gemini_md_even_when_file_exists() {
    let tmp = TempDir::new().unwrap();
    let tool_free_dir = tmp.path().join("acp-tool-free").join("run-999");
    std::fs::create_dir_all(&tool_free_dir).unwrap();
    std::fs::write(
        tool_free_dir.join("GEMINI.md"),
        "# MUST NEVER BE INJECTED IN TOOL-FREE\n",
    )
    .unwrap();

    let cfg: WorkspaceContextsConfig = serde_json::from_str(
        r#"{ "default": { "bridge_node": "local-win", "inject_orca_host_env": true } }"#,
    )
    .unwrap();
    let composed = cfg.compose_prompt(
        &tool_free_dir.to_string_lossy(),
        "Generate a title",
        true,
        false,
        &OrcaHostEnv::default(),
    );
    assert_eq!(composed.effective_text, "Generate a title");
    assert!(!composed.injected_first_turn_context);
    assert!(!composed.effective_text.contains("MUST NEVER BE INJECTED"));
}

#[test]
fn mock_acp_slash_deferral_turn2_gemini_md_injection_and_clean_history() {
    let tmp = TempDir::new().unwrap();
    let bot_dir = tmp.path().join("bot-workspace");
    std::fs::create_dir_all(&bot_dir).unwrap();
    std::fs::write(
        bot_dir.join("GEMINI.md"),
        "# Bot Rules\n\n## SOUL.md\n严格遵守 Bot 规则。\n\n## MEMORY.md\n- 记忆条目 A\n",
    )
    .unwrap();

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
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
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

    let (new_resp, _) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": bot_dir.to_string_lossy()}}),
        1,
    );
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // Turn 1: slash command -> defers GEMINI.md and host env
    let (t1_resp, t1_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"/status"}]}}),
        2,
    );
    assert_eq!(t1_resp["result"]["stopReason"], "end_turn");
    let t1_text = collect_agent_text(&t1_notifs);
    assert!(!t1_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!t1_text.contains("严格遵守 Bot 规则"));

    // Turn 2: real prompt -> injects host env + GEMINI.md
    let (t2_resp, t2_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"你好，汇报状态"}]}}),
        3,
    );
    assert_eq!(t2_resp["result"]["stopReason"], "end_turn");
    let t2_text = collect_agent_text(&t2_notifs);
    assert!(t2_text.contains("## Orca host environment"));
    assert!(t2_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(t2_text.contains("严格遵守 Bot 规则"));
    assert!(t2_text.contains("记忆条目 A"));

    // Turn 3: follow-up -> NO re-injection of GEMINI.md
    let (t3_resp, t3_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"第二轮追问"}]}}),
        4,
    );
    assert_eq!(t3_resp["result"]["stopReason"], "end_turn");
    let t3_text = collect_agent_text(&t3_notifs);
    assert!(!t3_text.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!t3_text.contains("严格遵守 Bot 规则"));

    // Verify sessions.json user history is completely clean (zero GEMINI.md pollution)
    let sessions_raw = std::fs::read_to_string(tmp.path().join("sessions.json")).unwrap();
    let sessions_json: Value = serde_json::from_str(&sessions_raw).unwrap();
    let history = sessions_json["sessions"][&sid]["history"]
        .as_array()
        .expect("history array");
    let saved_users: Vec<&str> = history
        .iter()
        .filter_map(|h| h["user"].as_str())
        .collect();
    assert_eq!(saved_users, vec!["/status", "你好，汇报状态", "第二轮追问"]);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn mock_acp_injects_gemini_md_without_workspace_contexts_json_and_respects_no_workspace_context() {
    let tmp = TempDir::new().unwrap();
    let proj_dir = tmp.path().join("plain-project");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join("GEMINI.md"),
        "# Project Guide\nAlways run cargo test before committing.\n",
    )
    .unwrap();

    // 1. Default run with NO workspace-contexts.json -> still injects GEMINI.md on Turn 1 only
    let run_two_turns = |extra_args: &[&str]| -> (String, String) {
        let data_dir = TempDir::new().unwrap();
        let mut child = StdCommand::new(BIN)
            .env_remove("GEMINI_WEB_ACP_CDP_URL")
            .env_remove("GEMINI_WEB_ACP_BRIDGE_NODE")
            .env_remove("GEMINI_WEB_ACP_PER_TURN_PREFIX")
            .env_remove("GEMINI_WEB_ACP_WORKSPACE_CONTEXTS")
            .args(["--acp", "--mock", "--data-dir"])
            .arg(data_dir.path())
            .args(extra_args)
            .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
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
                    assert!(n > 0);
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

        let (new_resp, _) = send_and_collect(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": proj_dir.to_string_lossy()}}),
            1,
        );
        let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

        let (_, n1) = send_and_collect(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"turn one"}]}}),
            2,
        );
        let (_, n2) = send_and_collect(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"turn two"}]}}),
            3,
        );

        drop(stdin);
        assert!(child.wait().unwrap().success());
        (collect_agent_text(&n1), collect_agent_text(&n2))
    };

    let (t1, t2) = run_two_turns(&[]);
    assert!(t1.contains(GEMINI_MD_SECTION_HEADING));
    assert!(t1.contains("Always run cargo test before committing."));
    assert!(!t2.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!t2.contains("Always run cargo test before committing."));

    // 2. With --no-workspace-context -> skips GEMINI.md completely
    let (disabled_t1, _) = run_two_turns(&["--no-workspace-context"]);
    assert!(!disabled_t1.contains(GEMINI_MD_SECTION_HEADING));
    assert!(!disabled_t1.contains("Always run cargo test before committing."));
}
