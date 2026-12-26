use gemini_web_acp::acp::{extract_prompt_payload, file_uri_to_local_path};
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::version_string;
use gemini_web_acp::gemini_web::inspect_doctor_workspace_and_skills;
use gemini_web_acp::markdown::html_to_markdown;
use gemini_web_acp::skills_index::{
    discover_skills_in_roots, normalize_and_truncate_description, SkillScope, DEFAULT_MAX_SKILLS,
    MAX_DESCRIPTION_CHARS,
};
use gemini_web_acp::workspace_context::{
    expand_template, OrcaHostEnv, WorkspaceContextDefaults, WorkspaceContextRule,
    WorkspaceContextsConfig,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

#[test]
fn version_string_reports_v040_and_orca_compat() {
    let v = version_string();
    assert_eq!(
        v,
        format!("0.68.0 (gemini-web-acp {})", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn skills_index_parses_frontmatter_only_handles_quoted_multiline_cjk_truncation_and_overrides() {
    let proj_tmp = TempDir::new().unwrap();
    let global_tmp = TempDir::new().unwrap();
    let proj_skills = proj_tmp.path().join(".agents").join("skills");
    let global_skills = global_tmp.path().join(".agents").join("skills");

    // 1. Project skill overriding a global skill with the same name (case-insensitive)
    let p_override = proj_skills.join("shared-skill");
    std::fs::create_dir_all(&p_override).unwrap();
    std::fs::write(
        p_override.join("SKILL.md"),
        "---\nname: Shared-Skill\ndescription: \"Project override with \\\"quotes\\\" and details\"\n---\nBODY_SECRET_DO_NOT_READ_PROJECT\n",
    )
    .unwrap();

    // 2. Project skill missing `name` in frontmatter -> falls back to folder name; long CJK description -> safe UTF-8 truncation <= 120 chars
    let p_cjk = proj_skills.join("cjk-folder-name");
    std::fs::create_dir_all(&p_cjk).unwrap();
    let long_cjk = "中文描述测试".repeat(30); // 180 chars
    std::fs::write(
        p_cjk.join("SKILL.md"),
        format!("---\ndescription: >-\n  {}\n  第二行补充内容\n---\nBODY_CJK_SECRET\n", long_cjk),
    )
    .unwrap();

    // 3. Global skill with folded block scalar `>-` (matches real Orca skills)
    let g_orca = global_skills.join("orca-cli");
    std::fs::create_dir_all(&g_orca).unwrap();
    std::fs::write(
        g_orca.join("SKILL.md"),
        "---\nname: orca-cli\ndescription: >-\n  Operate Orca-managed worktrees\n  and terminals cleanly.\n---\nBODY_ORCA_SECRET\n",
    )
    .unwrap();

    // 4. Global skill that should be shadowed by project `Shared-Skill`
    let g_shadowed = global_skills.join("shared-skill");
    std::fs::create_dir_all(&g_shadowed).unwrap();
    std::fs::write(
        g_shadowed.join("SKILL.md"),
        "---\nname: shared-skill\ndescription: Global version that must be overridden\n---\nBODY_GLOBAL_SECRET\n",
    )
    .unwrap();

    // 5. Malformed (unclosed frontmatter) and non-UTF-8 files must be skipped gracefully without panicking
    let g_bad = global_skills.join("bad-utf8");
    std::fs::create_dir_all(&g_bad).unwrap();
    std::fs::write(g_bad.join("SKILL.md"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    let g_unclosed = global_skills.join("unclosed");
    std::fs::create_dir_all(&g_unclosed).unwrap();
    std::fs::write(g_unclosed.join("SKILL.md"), "---\nname: unclosed\ndescription: oops\n").unwrap();

    // 6. Nested 2-level directory must NOT be scanned (strictly 1 level deep)
    let nested = proj_skills.join("wrapper").join("deep-skill");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(
        nested.join("SKILL.md"),
        "---\nname: deep-skill\ndescription: Should never be discovered\n---\n",
    )
    .unwrap();

    let index = discover_skills_in_roots(Some(&proj_skills), Some(&global_skills), DEFAULT_MAX_SKILLS);
    assert_eq!(index.omitted_count, 0);
    // Deterministic ordering: project alphabetically (`cjk-folder-name`, `Shared-Skill`), then global (`orca-cli`)
    let names: Vec<(&str, SkillScope)> = index
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.scope))
        .collect();
    assert_eq!(
        names,
        vec![
            ("cjk-folder-name", SkillScope::Project),
            ("Shared-Skill", SkillScope::Project),
            ("orca-cli", SkillScope::Global),
        ]
    );

    assert!(index.entries[0].description.chars().count() <= MAX_DESCRIPTION_CHARS);
    assert!(index.entries[0].description.ends_with("..."));
    assert_eq!(
        index.entries[1].description,
        "Project override with \"quotes\" and details"
    );
    assert_eq!(
        index.entries[2].description,
        "Operate Orca-managed worktrees and terminals cleanly."
    );

    let md = index.format_markdown_subsection().expect("non-empty markdown");
    assert!(md.contains("local host machine"));
    assert!(md.contains("orca skills get <name>"));
    assert!(!md.contains("BODY_SECRET_DO_NOT_READ_PROJECT"));
    assert!(!md.contains("BODY_CJK_SECRET"));
    assert!(!md.contains("BODY_ORCA_SECRET"));
    assert!(!md.contains("Global version that must be overridden"));
    assert!(!md.contains("deep-skill"));

    // Verify helper truncation directly on multi-byte boundary
    let trunc = normalize_and_truncate_description(&"测".repeat(130));
    assert_eq!(trunc.chars().count(), 120);
    assert!(trunc.ends_with("..."));
}

#[test]
fn skills_index_enforces_max_cap_and_inject_skills_index_opt_out() {
    let tmp = TempDir::new().unwrap();
    let skills_root = tmp.path().join(".agents").join("skills");
    for i in 0..30 {
        let dir = skills_root.join(format!("skill-{:02}", i));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: skill-{:02}\ndescription: Desc {}\n---\nBody\n", i, i),
        )
        .unwrap();
    }

    let capped = discover_skills_in_roots(Some(&skills_root), None, DEFAULT_MAX_SKILLS);
    assert_eq!(capped.entries.len(), 25);
    assert_eq!(capped.omitted_count, 5);
    let md = capped.format_markdown_subsection().unwrap();
    assert!(md.contains("(+5 more omitted)"));

    // Verify inject_skills_index defaults true when inject_orca_host_env=true, and remote rule can opt out
    let cfg: WorkspaceContextsConfig = serde_json::from_str(
        r#"{
            "default": {
                "bridge_node": "DESKTOP-ULIO8G8-win",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true
            },
            "rules": [
                {
                    "path": "D:\\Remote\\Node",
                    "bridge_node": "remote-linux-01",
                    "inject_skills_index": false
                }
            ]
        }"#,
    )
    .unwrap();
    let orca_env = OrcaHostEnv::default();

    let local_composed = cfg.compose_prompt_with_skills(
        r"D:\Local\Repo",
        "hello",
        true,
        false,
        &orca_env,
        Some(&capped),
    );
    assert!(local_composed
        .effective_text
        .contains("### Local host skills index"));
    assert!(local_composed.effective_text.contains("`skill-00`"));

    let remote_composed = cfg.compose_prompt_with_skills(
        r"D:\Remote\Node\app",
        "hello",
        true,
        false,
        &orca_env,
        Some(&capped),
    );
    assert!(remote_composed
        .effective_text
        .contains("## Orca host environment"));
    assert!(!remote_composed
        .effective_text
        .contains("### Local host skills index"));
}

#[test]
fn minor_1_normalize_markdown_tracks_fence_length_for_nested_backticks() {
    let html = r#"
        <div data-testid="code-block">
          <div data-suppress-highlight-to-ask=""><span>markdown</span></div>
          <pre><code>Outer intro

```rust
fn nested() {}
```


Trailing inside outer fence</code></pre>
        </div>
    "#;
    let md = html_to_markdown(html);
    assert!(md.starts_with("````markdown\n"), "got:\n{}", md);
    assert!(md.ends_with("\n````"), "got:\n{}", md);
    // Double blank line INSIDE the 4-backtick outer fence after inner ``` must remain preserved (not collapsed!)
    assert!(
        md.contains("```\n\n\nTrailing inside outer fence"),
        "inner ``` flipped fence state prematurely:\n{:?}",
        md
    );
}

#[test]
fn minor_2_unc_and_wsl_paths_in_file_uri_and_workspace_matching() {
    assert_eq!(
        file_uri_to_local_path("file://wsl.localhost/Ubuntu/home/lee/my%20app/main.rs"),
        Some(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\lee\my app\main.rs"))
    );
    assert_eq!(
        file_uri_to_local_path("file://fileserver/share/docs/spec.md"),
        Some(PathBuf::from(r"\\fileserver\share\docs\spec.md"))
    );
    assert_eq!(
        file_uri_to_local_path(r"\\wsl.localhost\Ubuntu\home\lee\repo"),
        Some(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\lee\repo"))
    );

    // UNC path matching in WorkspaceContextsConfig must NOT match POSIX `/wsl.localhost/...`
    let cfg = WorkspaceContextsConfig {
        default: None,
        rules: vec![
            WorkspaceContextRule {
                path: r"\\wsl.localhost\Ubuntu\home\lee".to_string(),
                first_turn_prefix: Some("WSL rule".to_string()),
                ..Default::default()
            },
            WorkspaceContextRule {
                path: "/wsl.localhost/Ubuntu/home/lee".to_string(),
                first_turn_prefix: Some("POSIX rule".to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert_eq!(
        cfg.build_prefix_for_cwd(r"\\WSL.LOCALHOST\ubuntu\home\lee\proj")
            .as_deref(),
        Some("WSL rule")
    );
    assert_eq!(
        cfg.build_prefix_for_cwd("/wsl.localhost/Ubuntu/home/lee/proj")
            .as_deref(),
        Some("POSIX rule")
    );
}

#[test]
fn minor_4_embedded_text_resource_with_png_uri_is_kept_as_text() {
    let blocks = json!([
        {
            "type": "resource",
            "resource": {
                "uri": "file:///D:/proj/diagram.png",
                "mimeType": "text/plain",
                "text": "ASCII diagram description"
            }
        }
    ]);
    let payload = extract_prompt_payload(Some(&blocks));
    assert!(
        payload.images.is_empty(),
        "embedded text resource with .png URI must NOT be misrouted as LocalPath image"
    );
    assert!(payload.text.contains("ASCII diagram description"));
    assert!(payload.text.contains("--- Context: D:/proj/diagram.png ---"));
}

#[test]
fn minor_5_expand_template_is_single_pass_no_double_substitution() {
    let out = expand_template(
        "cwd={cwd} node={bridge_node}",
        r"D:\tmp\{bridge_node}",
        Some("NODE-{cwd}"),
    );
    assert_eq!(out, r"cwd=D:\tmp\{bridge_node} node=NODE-{cwd}");
}

#[test]
fn minor_6_include_cwd_suppression_applies_across_default_and_wildcard_layers() {
    // File default sets inject_orca_host_env=false over env baseline that set include_cwd=true
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("workspace-contexts.json"),
        r#"{ "default": { "inject_orca_host_env": false, "per_turn_prefix": "" } }"#,
    )
    .unwrap();
    let (cfg, _) = WorkspaceContextsConfig::load_with_env_defaults(
        true,
        None,
        tmp.path(),
        Some("ENV-NODE"),
        None,
    )
    .unwrap()
    .unwrap();
    let res = cfg.resolve_for_cwd(r"D:\Any").unwrap();
    assert!(!res.inject_orca_host_env);
    assert!(!res.include_cwd);
    assert!(!res.inject_skills_index);

    // Wildcard "*" rule setting inject_orca_host_env=false suppresses inherited default include_cwd=true
    let wc_cfg = WorkspaceContextsConfig {
        default: Some(WorkspaceContextDefaults {
            inject_orca_host_env: Some(true),
            include_cwd: Some(true),
            ..Default::default()
        }),
        rules: vec![WorkspaceContextRule {
            path: "*".to_string(),
            inject_orca_host_env: Some(false),
            ..Default::default()
        }],
        ..Default::default()
    };
    let wc_res = wc_cfg.resolve_for_cwd(r"D:\Other").unwrap();
    assert!(!wc_res.inject_orca_host_env);
    assert!(!wc_res.include_cwd);
    assert!(wc_cfg.build_prefix_for_cwd(r"D:\Other").is_none());
}

#[test]
fn minor_7_doctor_honors_workspace_flags_surfaces_malformed_json_and_lists_skills() {
    let tmp = TempDir::new().unwrap();
    let bad_wc = tmp.path().join("bad-wc.json");
    std::fs::write(&bad_wc, "{ not valid json").unwrap();

    let skills_root = tmp.path().join("global").join(".agents").join("skills");
    let sk = skills_root.join("demo-skill");
    std::fs::create_dir_all(&sk).unwrap();
    std::fs::write(
        sk.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo\n---\n",
    )
    .unwrap();

    // 1. Explicit malformed --workspace-contexts surfaces error clearly
    let cmd = parse_args([
        "gemini-web-acp",
        "doctor",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--workspace-contexts",
        &bad_wc.to_string_lossy(),
    ])
    .unwrap();
    let Command::Doctor(args) = cmd else {
        panic!("expected Doctor command");
    };
    let (ws_line, sk_line, ws_err) =
        inspect_doctor_workspace_and_skills(&args, Some(tmp.path()), Some(&skills_root));
    assert!(ws_line.contains("INVALID"), "got: {}", ws_line);
    assert!(ws_err.is_some(), "expected malformed JSON error");
    assert!(sk_line.contains("1 discovered"), "got: {}", sk_line);
    assert!(sk_line.contains("demo-skill[global]"), "got: {}", sk_line);

    // 2. --no-workspace-context disables workspace loading cleanly even if file is malformed
    let cmd_disabled = parse_args([
        "gemini-web-acp",
        "doctor",
        "--data-dir",
        &tmp.path().to_string_lossy(),
        "--workspace-contexts",
        &bad_wc.to_string_lossy(),
        "--no-workspace-context",
    ])
    .unwrap();
    let Command::Doctor(args_disabled) = cmd_disabled else {
        panic!("expected Doctor command");
    };
    let (ws_line2, _, ws_err2) =
        inspect_doctor_workspace_and_skills(&args_disabled, Some(tmp.path()), Some(&skills_root));
    assert!(ws_line2.contains("disabled"), "got: {}", ws_line2);
    assert!(ws_err2.is_none());
}

#[test]
fn minor_8_slash_command_turn_1_defers_context_injected_until_turn_2_and_keeps_history_clean() {
    let tmp = TempDir::new().unwrap();
    let proj_dir = tmp.path().join("project");
    let proj_skill = proj_dir.join(".agents").join("skills").join("proj-local-skill");
    std::fs::create_dir_all(&proj_skill).unwrap();
    std::fs::write(
        proj_skill.join("SKILL.md"),
        "---\nname: proj-local-skill\ndescription: Local project helper skill\n---\nSECRET_SKILL_BODY\n",
    )
    .unwrap();

    std::fs::write(
        tmp.path().join("workspace-contexts.json"),
        r#"{
            "default": {
                "bridge_node": "DESKTOP-ULIO8G8-win",
                "per_turn_prefix": "@Http Only Sandbox Bridge",
                "inject_orca_host_env": true,
                "inject_skills_index": true,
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
        json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": proj_dir.to_string_lossy()}}),
        1,
    );
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // Turn 1: slash command -> skips host env AND leaves context_injected == false
    let (t1_resp, t1_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"/help"}]}}),
        2,
    );
    assert_eq!(t1_resp["result"]["stopReason"], "end_turn");
    let t1_text = collect_agent_text(&t1_notifs);
    assert!(!t1_text.contains("## Orca host environment"));

    // Verify context_injected is still false on disk after Turn 1 slash command
    let s_after_t1: Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("sessions.json")).unwrap())
            .unwrap();
    assert_eq!(s_after_t1["sessions"][&sid]["context_injected"], false);

    // Turn 2: real prompt -> NOW injects ## Orca host environment + .agents/skills index (without body!)
    let (t2_resp, t2_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"list skills"}]}}),
        3,
    );
    assert_eq!(t2_resp["result"]["stopReason"], "end_turn");
    let t2_text = collect_agent_text(&t2_notifs);
    assert!(t2_text.contains("## Orca host environment"));
    assert!(t2_text.contains("### Local host skills index"));
    assert!(t2_text.contains("`proj-local-skill`"));
    assert!(!t2_text.contains("SECRET_SKILL_BODY"));

    // Turn 3: follow-up -> NO duplicate host env or skills index
    let (t3_resp, t3_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"follow up"}]}}),
        4,
    );
    assert_eq!(t3_resp["result"]["stopReason"], "end_turn");
    let t3_text = collect_agent_text(&t3_notifs);
    assert!(t3_text.contains("@Http Only Sandbox Bridge"));
    assert!(!t3_text.contains("## Orca host environment"));
    assert!(!t3_text.contains("### Local host skills index"));

    // session/load replay must contain ONLY clean user prompts (zero skills index / host env)
    let (_, load_notifs) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":5,"method":"session/load","params":{"sessionId":sid}}),
        5,
    );
    let replayed_users: Vec<String> = load_notifs
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .filter_map(|n| n["params"]["update"]["content"]["text"].as_str().map(str::to_string))
        .collect();
    assert_eq!(replayed_users, vec!["/help", "list skills", "follow up"]);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
