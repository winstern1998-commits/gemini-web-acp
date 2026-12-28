use gemini_web_acp::workspace_context::{
    augment_orca_tidy_up_prompt, is_orca_tidy_up_prompt, is_orca_tool_free_cwd,
    normalize_orca_tidy_up_reply, WorkspaceContextsConfig, ORCA_TIDY_UP_FORMATTING_NOTE,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

struct RpcClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl RpcClient {
    fn spawn(data_dir: &Path, extra_args: &[&str], mock_delay_ms: u64) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("GEMINI_WEB_ACP_CDP_URL")
            .arg("--acp")
            .arg("--approval-mode")
            .arg("default")
            .arg("--mock")
            .arg("--data-dir")
            .arg(data_dir)
            .args(extra_args)
            .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", mock_delay_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("failed to spawn gemini-web-acp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        writeln!(self.stdin, "{}", line).expect("write to stdin");
        self.stdin.flush().expect("flush stdin");
    }

    fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "unexpected EOF from gemini-web-acp stdout");
        serde_json::from_str(line.trim()).unwrap_or_else(|e| {
            panic!("stdout emitted non-JSON line ({}): {:?}", e, line);
        })
    }

    fn read_until_id(&mut self, expected_id: u64) -> (Vec<Value>, Value) {
        let mut notifications = Vec::new();
        loop {
            let msg = self.read_msg();
            if msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                return (notifications, msg);
            }
            notifications.push(msg);
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {:?}", status);
    }
}

#[test]
fn detects_orca_tool_free_cwd_windows_posix_and_case_insensitive() {
    assert!(is_orca_tool_free_cwd(Path::new(
        r"C:\Users\example\AppData\Roaming\orca\acp-tool-free\run-123456"
    )));
    assert!(is_orca_tool_free_cwd(Path::new(
        "/home/example/.config/orca/acp-tool-free/run-abcdef"
    )));
    assert!(is_orca_tool_free_cwd(Path::new(
        r"D:\data\roaming\ACP-TOOL-FREE\run-999"
    )));
    assert!(is_orca_tool_free_cwd(Path::new(
        "/tmp/orca/acp-tool-free"
    )));

    // Negative cases: normal workspaces and partial segment names
    assert!(!is_orca_tool_free_cwd(Path::new(
        r"C:\projects\gemini-web-acp"
    )));
    assert!(!is_orca_tool_free_cwd(Path::new(
        "/home/example/acp-tool-free-backup/run-1"
    )));
    assert!(!is_orca_tool_free_cwd(Path::new(
        "/home/example/my-acp-tool-free/run-1"
    )));
    assert!(!is_orca_tool_free_cwd(Path::new("")));
}

#[test]
fn detects_orca_tidy_up_prompt_positive_and_negative() {
    let prompt = "Tidy-up: tidy your memory files.\n\nReply with:\nBEGIN MEMORY.md\n...\nEND MEMORY.md\n\nOr reply with: MEMORY.md unchanged";
    assert!(is_orca_tidy_up_prompt(prompt));

    // Leading whitespace and case-insensitive prefix
    let prompt_ws = "\n  tidy-up: tidy your memory\nUse BEGIN MEMORY.md and END MEMORY.md.";
    assert!(is_orca_tidy_up_prompt(prompt_ws));

    // Negative cases
    assert!(!is_orca_tidy_up_prompt("Please tidy up this Rust module."));
    assert!(!is_orca_tidy_up_prompt(
        "Explain how BEGIN MEMORY.md and END MEMORY.md work in Orca."
    ));
    assert!(!is_orca_tidy_up_prompt(
        "Tidy-up: tidy your memory without any protocol markers."
    ));
}

#[test]
fn workspace_contexts_skips_injection_for_acp_tool_free_cwd() {
    let cfg: WorkspaceContextsConfig = serde_json::from_value(json!({
        "default": {
            "bridge_node": "demo-node",
            "per_turn_prefix": "@Http Only Sandbox Bridge",
            "inject_orca_host_env": true
        }
    }))
    .unwrap();

    assert!(cfg
        .resolve_for_cwd(r"C:\Users\example\AppData\Roaming\orca\acp-tool-free\run-abc123")
        .is_none());
    assert!(cfg
        .resolve_for_cwd("/home/example/.config/orca/acp-tool-free/run-xyz")
        .is_none());
    assert!(cfg.resolve_for_cwd(r"C:\projects\my-repo").is_some());
}

#[test]
fn normalize_splits_glued_end_memory_marker_repro_case() {
    let input = "BEGIN MEMORY.md\n# Memory\n\n- 2026-12-28 教训：检查解析器边界与行尾标记。 END MEMORY.md";
    let expected =
        "BEGIN MEMORY.md\n# Memory\n\n- 2026-12-28 教训：检查解析器边界与行尾标记。\nEND MEMORY.md";
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);
}

#[test]
fn normalize_handles_multi_block_glued_end_and_begin_markers() {
    let input = "BEGIN MEMORY.md # Main Memory\n- Item A END MEMORY.md BEGIN memory/nas-setup.md\n- Drive layout note END memory/nas-setup.md BEGIN REPLACED\nold-topic.md END REPLACED";
    let expected = concat!(
        "BEGIN MEMORY.md\n",
        "# Main Memory\n",
        "- Item A\n",
        "END MEMORY.md\n",
        "BEGIN memory/nas-setup.md\n",
        "- Drive layout note\n",
        "END memory/nas-setup.md\n",
        "BEGIN REPLACED\n",
        "old-topic.md\n",
        "END REPLACED"
    );
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);
}

#[test]
fn normalize_unwraps_outer_markdown_and_text_code_fences() {
    let input = "```markdown\nBEGIN MEMORY.md\n- Clean bullet END MEMORY.md\n```";
    let expected = "BEGIN MEMORY.md\n- Clean bullet\nEND MEMORY.md";
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);

    let input_text = "```text\nBEGIN MEMORY.md\n- Line 1\nEND MEMORY.md\n```";
    let expected_text = "BEGIN MEMORY.md\n- Line 1\nEND MEMORY.md";
    assert_eq!(normalize_orca_tidy_up_reply(input_text), expected_text);
}

#[test]
fn normalize_strips_bold_and_backtick_marker_wrappers() {
    let input = "**BEGIN MEMORY.md**\n- Note one\n- Note two ` END MEMORY.md `\n**BEGIN memory/project_v2.md**\n- Detail\n**END memory/project_v2.md**";
    let expected = concat!(
        "BEGIN MEMORY.md\n",
        "- Note one\n",
        "- Note two\n",
        "END MEMORY.md\n",
        "BEGIN memory/project_v2.md\n",
        "- Detail\n",
        "END memory/project_v2.md"
    );
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);
}

#[test]
fn normalize_preserves_memory_unchanged_plain_bold_and_fenced() {
    assert_eq!(
        normalize_orca_tidy_up_reply("MEMORY.md unchanged"),
        "MEMORY.md unchanged"
    );
    assert_eq!(
        normalize_orca_tidy_up_reply("**MEMORY.md unchanged**"),
        "MEMORY.md unchanged"
    );
    assert_eq!(
        normalize_orca_tidy_up_reply("` MEMORY.md unchanged `"),
        "MEMORY.md unchanged"
    );
    assert_eq!(
        normalize_orca_tidy_up_reply("```text\nMEMORY.md unchanged\n```"),
        "MEMORY.md unchanged"
    );
}

#[test]
fn normalize_is_idempotent_on_clean_reply() {
    let clean = concat!(
        "BEGIN MEMORY.md\n",
        "# Memory\n\n",
        "- Note: Orca expects BEGIN MEMORY.md and END MEMORY.md on their own lines.\n",
        "END MEMORY.md\n\n",
        "BEGIN memory/setup-notes.md\n",
        "- Keep lines concise.\n",
        "END memory/setup-notes.md"
    );
    assert_eq!(normalize_orca_tidy_up_reply(clean), clean);
    assert_eq!(
        normalize_orca_tidy_up_reply(&normalize_orca_tidy_up_reply(clean)),
        clean
    );
}

#[test]
fn acp_mock_tool_free_session_defaults_to_chat_suppresses_tool_calls_and_normalizes_tidy_up() {
    let tmp = TempDir::new().unwrap();
    // Explicitly start server with default_session_mode=task + bridge env baseline
    // to verify acp-tool-free overrides to Chat, skips Bridge injection, suppresses tool_call,
    // and normalizes Tidy-up END MEMORY.md onto its own line.
    let mut client = RpcClient::spawn(
        tmp.path(),
        &["--session-mode", "task", "--delivery-mode", "stream"],
        5,
    );

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    // Create session in an Orca acp-tool-free workspace
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": "/tmp/orca/roaming/acp-tool-free/run-test01",
            "mcpServers": []
        }
    }));
    let (_, new_resp) = client.read_until_id(2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    // Verify default session_mode is automatically Chat (not Task)
    let config_options = new_resp["result"]["configOptions"]
        .as_array()
        .expect("configOptions array");
    let session_mode_opt = config_options
        .iter()
        .find(|o| o["id"] == "session_mode")
        .expect("session_mode config option");
    assert_eq!(
        session_mode_opt["currentValue"], "chat",
        "acp-tool-free session must default to Chat mode"
    );

    // 1. Send a prompt with [mock-confirm] to verify tool_call / permission requests are suppressed
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "Summarize briefly [mock-confirm]" }]
        }
    }));
    let (confirm_notifs, confirm_resp) = client.read_until_id(3);
    assert_eq!(confirm_resp["result"]["stopReason"], "end_turn");
    assert!(
        confirm_notifs.iter().all(|n| {
            let su = n.pointer("/params/update/sessionUpdate").and_then(|v| v.as_str());
            su != Some("tool_call") && su != Some("tool_call_update")
                && n.get("method").and_then(|v| v.as_str()) != Some("session/request_permission")
        }),
        "acp-tool-free session must never emit tool_call, tool_call_update, or session/request_permission: {:?}",
        confirm_notifs
    );

    // 2. Send an Orca Tidy-up prompt and verify normalized END MEMORY.md on its own line
    let tidy_prompt = "Tidy-up: tidy your memory.\nWrap output with BEGIN MEMORY.md and END MEMORY.md.";
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": tidy_prompt }]
        }
    }));
    let (tidy_notifs, tidy_resp) = client.read_until_id(4);
    assert_eq!(tidy_resp["result"]["stopReason"], "end_turn");
    assert!(
        tidy_notifs.iter().all(|n| {
            let su = n.pointer("/params/update/sessionUpdate").and_then(|v| v.as_str());
            su != Some("tool_call") && su != Some("tool_call_update")
        }),
        "Tidy-up turn must never emit tool_call notifications: {:?}",
        tidy_notifs
    );

    let msg_chunks: Vec<&str> = tidy_notifs
        .iter()
        .filter(|n| n.pointer("/params/update/sessionUpdate").and_then(|v| v.as_str()) == Some("agent_message_chunk"))
        .filter_map(|n| n.pointer("/params/update/content/text").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(
        msg_chunks.len(),
        1,
        "Tidy-up turn should emit a single normalized final agent_message_chunk: {:?}",
        msg_chunks
    );
    let reply = msg_chunks[0];
    let lines: Vec<&str> = reply.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("BEGIN MEMORY.md"),
        "expected BEGIN MEMORY.md on first line: {:?}",
        reply
    );
    assert_eq!(
        lines.last().copied(),
        Some("END MEMORY.md"),
        "expected END MEMORY.md strictly on its own line: {:?}",
        reply
    );

    client.shutdown();
}

#[test]
fn normalize_splits_no_space_cjk_and_punctuation_glued_end_markers_without_mid_word_false_positives() {
    // No-space CJK/ASCII punctuation glued END markers
    let input = concat!(
        "BEGIN MEMORY.md\n",
        "- 2026-12-28 教训：无空格句号粘连。END MEMORY.md\n",
        "BEGIN memory/nas.md\n",
        "- Drive layout note.END memory/nas.md\n",
        "BEGIN REPLACED\n",
        "- （旧主题说明）END REPLACED"
    );
    let expected = concat!(
        "BEGIN MEMORY.md\n",
        "- 2026-12-28 教训：无空格句号粘连。\n",
        "END MEMORY.md\n",
        "BEGIN memory/nas.md\n",
        "- Drive layout note.\n",
        "END memory/nas.md\n",
        "BEGIN REPLACED\n",
        "- （旧主题说明）\n",
        "END REPLACED"
    );
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);

    // No-space CJK punctuation glued before inline `END ... BEGIN ...`
    let inline_glued = "- 教训总结。END MEMORY.md BEGIN memory/nas.md\n- 下一条。END memory/nas.md";
    let inline_expected = concat!(
        "- 教训总结。\n",
        "END MEMORY.md\n",
        "BEGIN memory/nas.md\n",
        "- 下一条。\n",
        "END memory/nas.md"
    );
    assert_eq!(normalize_orca_tidy_up_reply(inline_glued), inline_expected);

    // Negative mid-word / identifier false-positive protection
    let negative = concat!(
        "BEGIN MEMORY.md\n",
        "- Use APPEND MEMORY.md for logging.\n",
        "- Do not split APPEND MEMORY.md\n",
        "- Keep MY_END MEMORY.md intact\n",
        "END MEMORY.md"
    );
    assert_eq!(normalize_orca_tidy_up_reply(negative), negative);
}

#[test]
fn acp_mock_tool_free_session_allows_explicit_session_mode_override_to_task() {
    let tmp = TempDir::new().unwrap();
    let mut client = RpcClient::spawn(tmp.path(), &["--session-mode", "task"], 5);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": "/tmp/orca/roaming/acp-tool-free/run-override",
            "mcpServers": []
        }
    }));
    let (_, new_resp) = client.read_until_id(2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let initial_mode = new_resp["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "session_mode")
        .unwrap()["currentValue"]
        .as_str()
        .unwrap();
    assert_eq!(initial_mode, "chat");

    // Explicit user override via session/set_config_option must switch to task
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": "session_mode",
            "value": "task"
        }
    }));
    let (_, set_resp) = client.read_until_id(3);
    let updated_mode = set_resp["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "session_mode")
        .unwrap()["currentValue"]
        .as_str()
        .unwrap();
    assert_eq!(
        updated_mode, "task",
        "explicit session/set_config_option must override acp-tool-free Chat default"
    );

    client.shutdown();
}

#[test]
fn normalize_restores_swallowed_memory_topic_placeholder_without_altering_valid_slugs() {
    let input = concat!(
        "BEGIN MEMORY.md\n",
        "# Memory\n\n",
        "One line per fact, newest first. Longer notes go in memory/.md.\n\n",
        "- Release process lives in memory/release.md.\n",
        "- Storage notes live in memory/nas-setup.md.\n",
        "- Standalone placeholder `memory/.md` also restores.\n",
        "- Guarded non-tokens: mymemory/.md and memory/.mdx stay untouched.\n",
        "END MEMORY.md\n\n",
        "BEGIN memory/release.md\n",
        "- Tag after QA passes.\n",
        "END memory/release.md\n\n",
        "BEGIN memory/nas-setup.md\n",
        "- Drive bay map.\n",
        "END memory/nas-setup.md"
    );
    let expected = concat!(
        "BEGIN MEMORY.md\n",
        "# Memory\n\n",
        "One line per fact, newest first. Longer notes go in memory/<topic>.md.\n\n",
        "- Release process lives in memory/release.md.\n",
        "- Storage notes live in memory/nas-setup.md.\n",
        "- Standalone placeholder `memory/<topic>.md` also restores.\n",
        "- Guarded non-tokens: mymemory/.md and memory/.mdx stay untouched.\n",
        "END MEMORY.md\n\n",
        "BEGIN memory/release.md\n",
        "- Tag after QA passes.\n",
        "END memory/release.md\n\n",
        "BEGIN memory/nas-setup.md\n",
        "- Drive bay map.\n",
        "END memory/nas-setup.md"
    );
    assert_eq!(normalize_orca_tidy_up_reply(input), expected);
    // Idempotent on second pass
    assert_eq!(normalize_orca_tidy_up_reply(expected), expected);

    // Also restores echoed template literals `BEGIN memory/.md` / `END memory/.md`
    let echoed = "BEGIN memory/.md\n- Example\nEND memory/.md";
    assert_eq!(
        normalize_orca_tidy_up_reply(echoed),
        "BEGIN memory/<topic>.md\n- Example\nEND memory/<topic>.md"
    );
}

#[test]
fn augment_orca_tidy_up_prompt_appends_cap_reminder_only_for_tidy_up() {
    let tidy_prompt = concat!(
        "Tidy-up: tidy your memory files.\n\n",
        "Reply with:\n",
        "BEGIN MEMORY.md\n",
        "...\n",
        "END MEMORY.md\n"
    );
    let augmented = augment_orca_tidy_up_prompt(tidy_prompt);
    assert!(augmented.starts_with(tidy_prompt.trim_end()));
    assert!(augmented.ends_with(ORCA_TIDY_UP_FORMATTING_NOTE));
    assert!(augmented.contains("at most 6"));
    assert!(augmented.contains("memory/<topic>.md"));
    assert!(is_orca_tidy_up_prompt(&augmented));
    // Idempotent if called twice
    assert_eq!(augment_orca_tidy_up_prompt(&augmented), augmented);

    // Strict no-op on non-Tidy-up prompts (normal chat and acp-tool-free chat naming)
    let normal_chat = "Help me refactor this Rust function.";
    assert_eq!(augment_orca_tidy_up_prompt(normal_chat), normal_chat);

    let chat_naming = "Generate a concise 3-5 word title for this conversation.";
    assert_eq!(augment_orca_tidy_up_prompt(chat_naming), chat_naming);

    let mentions_markers = "Explain what BEGIN MEMORY.md and END MEMORY.md mean.";
    assert_eq!(
        augment_orca_tidy_up_prompt(mentions_markers),
        mentions_markers
    );
}
