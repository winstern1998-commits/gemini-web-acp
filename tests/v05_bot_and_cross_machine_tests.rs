use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::version_string;
use gemini_web_acp::gemini_web::inspect_doctor_workspace_and_skills;
use gemini_web_acp::skills_index::{
    discover_skills_in_roots_with_bot, SkillScope, DEFAULT_MAX_SKILLS,
};
use gemini_web_acp::workspace_context::{
    expand_template_full, is_orca_bot_workspace, OrcaHostEnv, WorkspaceContextsConfig,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

#[test]
fn version_string_reports_v050_and_orca_compat() {
    assert_eq!(
        version_string(),
        format!("0.68.0 (gemini-web-acp {})", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn bot_workspace_auto_detection_override_skills_discovery_and_prompt() {
    // 1. Path pattern detection (`\.orca\bots\<name>` and POSIX `/.orca/bots/<name>`)
    assert!(is_orca_bot_workspace(r"C:\Users\Lee\.orca\bots\ops-bot"));
    assert!(is_orca_bot_workspace("/home/lee/.orca/bots/helper"));
    assert!(!is_orca_bot_workspace(r"C:\Users\Lee\.orca\bots\"));
    assert!(!is_orca_bot_workspace(r"D:\Other\projects\gemini-web-acp"));

    // 2. Directory file detection (`bot.json` + `SOUL.md` read-only existence check)
    let tmp = TempDir::new().unwrap();
    let bot_dir = tmp.path().join("my-custom-bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    assert!(!is_orca_bot_workspace(&bot_dir.to_string_lossy()));

    std::fs::write(bot_dir.join("bot.json"), r#"{"name":"test"}"#).unwrap();
    assert!(!is_orca_bot_workspace(&bot_dir.to_string_lossy()));

    std::fs::write(bot_dir.join("SOUL.md"), "# Test Bot\n").unwrap();
    assert!(is_orca_bot_workspace(&bot_dir.to_string_lossy()));

    // 3. Bot skills scanning: `<cwd>/skills/` overrides `.agents/skills/` and global `~/.agents/skills/`
    let bot_skills = bot_dir.join("skills");
    let proj_skills = bot_dir.join(".agents").join("skills");
    let global_skills = tmp.path().join("global").join(".agents").join("skills");
    std::fs::create_dir_all(bot_skills.join("bot-check")).unwrap();
    std::fs::write(
        bot_skills.join("bot-check").join("SKILL.md"),
        "---\nname: bot-check\ndescription: Custom bot skill\n---\nBODY_HIDDEN\n",
    )
    .unwrap();
    std::fs::create_dir_all(bot_skills.join("shared")).unwrap();
    std::fs::write(
        bot_skills.join("shared").join("SKILL.md"),
        "---\nname: shared\ndescription: Bot wins over project/global\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(proj_skills.join("shared")).unwrap();
    std::fs::write(
        proj_skills.join("shared").join("SKILL.md"),
        "---\nname: shared\ndescription: Project version\n---\n",
    )
    .unwrap();
    std::fs::create_dir_all(global_skills.join("orca-cli")).unwrap();
    std::fs::write(
        global_skills.join("orca-cli").join("SKILL.md"),
        "---\nname: orca-cli\ndescription: Global orca cli\n---\n",
    )
    .unwrap();

    let skills = discover_skills_in_roots_with_bot(
        Some(&bot_skills),
        Some(&proj_skills),
        Some(&global_skills),
        DEFAULT_MAX_SKILLS,
    );
    let summary: Vec<(&str, SkillScope)> = skills
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.scope))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("bot-check", SkillScope::Bot),
            ("shared", SkillScope::Bot),
            ("orca-cli", SkillScope::Global),
        ]
    );

    // 4. Bot-mode prompt content + `bot_mode: false` override
    let cfg: WorkspaceContextsConfig = serde_json::from_str(&format!(
        r#"{{
            "local_bridge_node": "local-win-host",
            "default": {{
                "bridge_node": "local-win-host",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "inject_skills_index": true,
                "include_cwd": true
            }},
            "rules": [
                {{
                    "path": {},
                    "bot_mode": false
                }}
            ]
        }}"#,
        serde_json::to_string(&tmp.path().join("forced-off-bot").to_string_lossy()).unwrap()
    ))
    .unwrap();

    let orca_env = OrcaHostEnv::default();
    let bot_prompt = cfg.compose_prompt_with_skills(
        &bot_dir.to_string_lossy(),
        "检查今天的状态",
        true,
        false,
        &orca_env,
        Some(&skills),
    );
    assert!(bot_prompt.effective_text.starts_with("@Http Only Sandbox Bridge\n\n## Orca host environment"));
    assert!(bot_prompt.effective_text.contains("**Orca Bot**"));
    assert!(bot_prompt.effective_text.contains("SOUL.md"));
    assert!(bot_prompt.effective_text.contains("MEMORY.md"));
    assert!(bot_prompt.effective_text.contains("orca bot"));
    assert!(bot_prompt.effective_text.contains("NO_REPLY"));
    assert!(bot_prompt.effective_text.contains("`bot-check` (bot)"));
    assert!(!bot_prompt.effective_text.contains("BODY_HIDDEN"));

    // Verify `bot_mode: false` override disables Bot mode even if directory has bot.json + SOUL.md
    let forced_off = tmp.path().join("forced-off-bot");
    std::fs::create_dir_all(&forced_off).unwrap();
    std::fs::write(forced_off.join("bot.json"), "{}").unwrap();
    std::fs::write(forced_off.join("SOUL.md"), "# Off\n").unwrap();
    let resolved_off = cfg.resolve_for_cwd(&forced_off.to_string_lossy()).unwrap();
    assert!(!resolved_off.bot_mode);
}

#[test]
fn cross_machine_targets_dual_layer_prompt_and_template_expansion() {
    let cfg: WorkspaceContextsConfig = serde_json::from_str(
        r#"{
            "local_bridge_node": "local-win-host",
            "targets": [
                {
                    "alias": "hk-vps",
                    "node_id": "remote-vps-node-01",
                    "os": "Linux (x86_64, bash)",
                    "default_cwd": "/root",
                    "description": "Remote Linux VPS"
                },
                {
                    "alias": "gpu-box",
                    "node_id": "remote-gpu-node-02",
                    "os": "Linux (x86_64, bash)",
                    "default_cwd": "/workspace",
                    "description": "Training host"
                }
            ],
            "default": {
                "bridge_node": "local-win-host",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "include_cwd": true
            },
            "rules": [
                {
                    "path": "D:\\Projects\\remote-train",
                    "target": "gpu-box",
                    "remote_cwd": "/workspace/train",
                    "inject_skills_index": false,
                    "first_turn_prefix": "Target={bridge_node} Remote={remote_cwd} Local={cwd}"
                }
            ]
        }"#,
    )
    .unwrap();

    let orca_env = OrcaHostEnv::default();

    // 1. Cross-machine rule produces dual-layer prompt (Remote execution target + Local Orca host + Available Bridge targets)
    let remote = cfg.compose_prompt(
        r"D:\Projects\remote-train\src",
        "跑一下训练",
        true,
        false,
        &orca_env,
    );
    assert!(remote.effective_text.contains("### Remote execution target"));
    assert!(remote
        .effective_text
        .contains("`gpu-box` -> node `remote-gpu-node-02`"));
    assert!(remote.effective_text.contains("- Remote CWD: /workspace/train"));
    assert!(remote.effective_text.contains("start_job"));
    assert!(remote.effective_text.contains("NEVER pass local Windows paths"));
    assert!(remote.effective_text.contains("### Local Orca host"));
    assert!(remote
        .effective_text
        .contains("- Local host Bridge node: `local-win-host`"));
    assert!(remote
        .effective_text
        .contains(r"- Local Orca host CWD: D:\Projects\remote-train\src"));
    assert!(remote.effective_text.contains("### Available Bridge targets"));
    assert!(remote
        .effective_text
        .contains("`hk-vps` -> `remote-vps-node-01`"));
    assert!(remote.effective_text.contains(
        r"Target=remote-gpu-node-02 Remote=/workspace/train Local=D:\Projects\remote-train\src"
    ));

    // 2. Local session still gets `Available Bridge targets` so user can naturally say "去 hk-vps..."
    let local = cfg.compose_prompt(
        r"D:\Projects\local-app",
        "去 hk-vps 看一下状态",
        true,
        false,
        &orca_env,
    );
    assert!(local.effective_text.contains("### Available Bridge targets"));
    assert!(local
        .effective_text
        .contains("`hk-vps` -> `remote-vps-node-01`"));
    assert!(!local.effective_text.contains("### Remote execution target"));

    // 3. Single-pass template expansion prevents double-substitution across {cwd}/{bridge_node}/{remote_cwd}
    let expanded = expand_template_full(
        "{cwd}|{bridge_node}|{remote_cwd}",
        "{remote_cwd}",
        Some("{cwd}"),
        Some("{bridge_node}"),
    );
    assert_eq!(expanded, "{remote_cwd}|{cwd}|{bridge_node}");
}

#[test]
fn v04_minor_1_single_giant_line_skill_md_is_hard_capped_by_read_take() {
    let tmp = TempDir::new().unwrap();
    let skills_root = tmp.path().join(".agents").join("skills");
    let huge_dir = skills_root.join("giant-single-line");
    std::fs::create_dir_all(&huge_dir).unwrap();

    // 1 MiB file starting with `---\n` followed by a single 1 MiB line with NO newline and NO closing `---`
    let mut payload = String::with_capacity(1024 * 1024 + 16);
    payload.push_str("---\n");
    for _ in 0..(1024 * 1024) {
        payload.push('a');
    }
    std::fs::write(huge_dir.join("SKILL.md"), payload).unwrap();

    let index = discover_skills_in_roots_with_bot(None, Some(&skills_root), None, DEFAULT_MAX_SKILLS);
    assert!(
        index.is_empty(),
        "unclosed giant single-line frontmatter must be skipped cleanly without OOM"
    );
}

#[test]
fn v04_minor_2_legacy_resumed_session_does_not_receive_surprise_turn1_injection() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("workspace-contexts.json"),
        r#"{
            "default": {
                "bridge_node": "local-win-host",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "include_cwd": true
            }
        }"#,
    )
    .unwrap();

    // Seed a legacy pre-v0.3 session on disk: has history + conversation_url, but NO context_injected / context_deferred fields
    let legacy_sid = "legacy-pre-v03-session";
    std::fs::write(
        tmp.path().join("sessions.json"),
        json!({
            "sessions": {
                legacy_sid: {
                    "session_id": legacy_sid,
                    "cwd": "D:\\Other\\projects\\gemini-web-acp",
                    "model": "neon",
                    "conversation_url": "https://gemini.google.com/app/legacy12345",
                    "history": [
                        {
                            "user": "earlier turn",
                            "thoughts": [],
                            "assistant": "earlier reply",
                            "timestamp_secs": 1700000000
                        }
                    ],
                    "created_at_secs": 1700000000,
                    "updated_at_secs": 1700000001
                }
            }
        })
        .to_string(),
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

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/prompt",
            "params": {
                "sessionId": legacy_sid,
                "prompt": [{"type": "text", "text": "follow up on legacy chat"}]
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut msg_text = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0);
        let msg: Value = serde_json::from_str(line.trim()).unwrap();
        if msg.get("id").and_then(|v| v.as_i64()) == Some(1) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        if msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
            if let Some(t) = msg["params"]["update"]["content"]["text"].as_str() {
                msg_text.push_str(t);
            }
        }
    }

    // Per-turn prefix is still applied, but legacy session MUST NOT get a surprise ## Orca host environment block!
    assert!(msg_text.contains("@Http Only Sandbox Bridge"));
    assert!(msg_text.contains("follow up on legacy chat"));
    assert!(
        !msg_text.contains("## Orca host environment"),
        "legacy resumed session must NOT receive surprise Turn-1 host env:\n{}",
        msg_text
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn doctor_reports_targets_and_bot_mode_skills() {
    let tmp = TempDir::new().unwrap();
    let bot_dir = tmp.path().join("bot-home");
    std::fs::create_dir_all(bot_dir.join("skills").join("bot-helper")).unwrap();
    std::fs::write(bot_dir.join("bot.json"), "{}").unwrap();
    std::fs::write(bot_dir.join("SOUL.md"), "# Bot\n").unwrap();
    std::fs::write(
        bot_dir.join("skills").join("bot-helper").join("SKILL.md"),
        "---\nname: bot-helper\ndescription: Helps the bot\n---\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("workspace-contexts.json"),
        r#"{
            "targets": [
                { "alias": "hk-vps", "node_id": "node-1" }
            ],
            "default": { "inject_orca_host_env": true }
        }"#,
    )
    .unwrap();

    let cmd = parse_args([
        "gemini-web-acp",
        "doctor",
        "--data-dir",
        &tmp.path().to_string_lossy(),
    ])
    .unwrap();
    let Command::Doctor(args) = cmd else {
        panic!("expected Doctor");
    };
    let (ws_line, sk_line, err) =
        inspect_doctor_workspace_and_skills(&args, Some(&bot_dir), None);
    assert!(err.is_none());
    assert!(ws_line.contains("targets=1 [hk-vps]"), "got: {}", ws_line);
    assert!(ws_line.contains("bot_mode=true"), "got: {}", ws_line);
    assert!(sk_line.contains("bot-helper[bot]"), "got: {}", sk_line);
}
