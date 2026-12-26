use gemini_web_acp::acp::extract_prompt_payload;
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{resolve_default_model, version_string, ModelChoice};
use gemini_web_acp::markdown::html_to_markdown;
use gemini_web_acp::workspace_context::{
    apply_workspace_prefix, WorkspaceContextRule, WorkspaceContextsConfig,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command as StdCommand, Stdio};
use tempfile::TempDir;

#[test]
fn version_string_reports_v030_and_orca_compat() {
    let v = version_string();
    assert!(v.starts_with("0.68.0 "), "unexpected version: {}", v);
    assert!(
        v.contains(&format!("gemini-web-acp {}", env!("CARGO_PKG_VERSION"))),
        "unexpected version: {}",
        v
    );
}

#[test]
fn workspace_contexts_matching_longest_prefix_case_insensitive_and_boundary_safe() {
    let cfg = WorkspaceContextsConfig {
        default: None,
        rules: vec![
            WorkspaceContextRule {
                path: r"D:\Projects".to_string(),
                first_turn_prefix: Some("Generic project rule".to_string()),
                include_cwd: Some(false),
                ..Default::default()
            },
            WorkspaceContextRule {
                path: r"D:\Projects\App".to_string(),
                first_turn_prefix: Some("Specific app rule".to_string()),
                include_cwd: Some(true),
                ..Default::default()
            },
            WorkspaceContextRule {
                path: r"D:\Proj".to_string(),
                first_turn_prefix: Some("Wrong boundary rule".to_string()),
                include_cwd: Some(false),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    // Longest-prefix + case-insensitive + mixed slash separators
    let matched = cfg
        .build_prefix_for_cwd("d:/projects/app/sub/dir")
        .expect("should match specific app rule");
    assert!(matched.contains("Specific app rule"), "got: {}", matched);
    assert!(
        matched.contains("[Workspace CWD: d:/projects/app/sub/dir]"),
        "got: {}",
        matched
    );

    // Boundary safety: D:\Projects2 must NOT match D:\Projects or D:\Proj
    assert_eq!(cfg.match_rule(r"D:\Projects2\foo"), None);

    // Exact match on parent dir
    let parent = cfg
        .build_prefix_for_cwd(r"D:\Projects\")
        .expect("should match parent");
    assert_eq!(parent, "Generic project rule");

    // Prefix application
    assert_eq!(
        apply_workspace_prefix("CTX", "Hello"),
        "CTX\n\nHello"
    );
}

#[test]
fn workspace_contexts_load_is_noop_when_missing_or_disabled() {
    let tmp = TempDir::new().unwrap();

    // Missing default file -> Ok(None) strict NO-OP
    assert!(WorkspaceContextsConfig::load(true, None, tmp.path())
        .unwrap()
        .is_none());

    // Create default workspace-contexts.json
    let cfg_path = tmp.path().join("workspace-contexts.json");
    std::fs::write(
        &cfg_path,
        r#"{
            "rules": [
                { "path": "D:\\Work\\Demo", "prefix": "Demo Context", "include_cwd": false }
            ]
        }"#,
    )
    .unwrap();

    // Disabled flag -> Ok(None) even when file exists
    assert!(WorkspaceContextsConfig::load(false, None, tmp.path())
        .unwrap()
        .is_none());

    // Enabled -> loads rule cleanly
    let (loaded, path) = WorkspaceContextsConfig::load(true, None, tmp.path())
        .unwrap()
        .expect("expected config");
    assert_eq!(path, cfg_path);
    assert_eq!(loaded.rules.len(), 1);
    assert_eq!(
        loaded.build_prefix_for_cwd(r"d:\work\demo\src").as_deref(),
        Some("Demo Context")
    );

    // Also accepts bare JSON array
    let arr_path = tmp.path().join("arr-contexts.json");
    std::fs::write(
        &arr_path,
        r#"[{ "path": "C:/Repo", "prefix": "Array Rule", "include_cwd": false }]"#,
    )
    .unwrap();
    let (arr_loaded, _) = WorkspaceContextsConfig::load(true, Some(&arr_path), tmp.path())
        .unwrap()
        .expect("expected array config");
    assert_eq!(
        arr_loaded.build_prefix_for_cwd(r"C:\Repo\pkg").as_deref(),
        Some("Array Rule")
    );
}

#[test]
fn parses_v03_workspace_context_cli_flags() {
    let cmd = parse_args([
        "gemini-web-acp",
        "--acp",
        "--workspace-contexts",
        r"D:\tmp\wc.json",
        "--no-workspace-context",
    ])
    .unwrap();
    match cmd {
        Command::Acp(a) => {
            assert_eq!(
                a.workspace_contexts_path.as_deref(),
                Some(std::path::Path::new(r"D:\tmp\wc.json"))
            );
            assert!(!a.workspace_context_enabled);
        }
        other => panic!("expected Acp, got {:?}", other),
    }
}

#[test]
fn default_model_resolution_follows_priority_cli_env_config_default() {
    let tmp = TempDir::new().unwrap();

    // 4. Built-in default is Neon
    assert_eq!(resolve_default_model(None, None, tmp.path()), ModelChoice::Neon);

    // 3. config.json default_model beats built-in default
    std::fs::write(
        tmp.path().join("config.json"),
        r#"{ "cdp_url": "http://127.0.0.1:9223", "default_model": "helium" }"#,
    )
    .unwrap();
    assert_eq!(
        resolve_default_model(None, None, tmp.path()),
        ModelChoice::Helium
    );

    // 2. Env var beats config.json
    assert_eq!(
        resolve_default_model(None, Some(ModelChoice::Carbon), tmp.path()),
        ModelChoice::Carbon
    );

    // 1. CLI flag beats env var and config.json
    assert_eq!(
        resolve_default_model(
            Some(ModelChoice::Neon),
            Some(ModelChoice::Carbon),
            tmp.path()
        ),
        ModelChoice::Neon
    );
}

#[test]
fn extracts_windows_percent_encoded_resource_links_and_embedded_text() {
    let blocks = json!([
        { "type": "text", "text": "Inspect these files" },
        {
            "type": "resource_link",
            "name": "测试 文件.rs",
            "uri": "file:///D:/My%20Projects/%E6%B5%8B%E8%AF%95%20%E6%96%87%E4%BB%B6.rs"
        },
        {
            "type": "resource_link",
            "name": "alias-name",
            "uri": "file:///D:/My%20Projects/notes.md#L10-L20"
        },
        {
            "type": "resource",
            "resource": {
                "uri": "file:///D:/My%20Projects/README.md",
                "mimeType": "text/markdown",
                "text": "Example:\n```rust\nfn hi() {}\n```"
            }
        }
    ]);

    let payload = extract_prompt_payload(Some(&blocks));
    assert!(payload.images.is_empty());
    assert!(
        payload
            .text
            .contains("[Referenced file: D:/My Projects/测试 文件.rs]"),
        "got:\n{}",
        payload.text
    );
    assert!(
        payload
            .text
            .contains("[Referenced file: alias-name (D:/My Projects/notes.md#L10-L20)]"),
        "got:\n{}",
        payload.text
    );
    // Embedded text containing triple backticks should use a 4-backtick outer fence
    assert!(
        payload
            .text
            .contains("--- Context: D:/My Projects/README.md ---\n````markdown\nExample:\n```rust\nfn hi() {}\n```\n````"),
        "got:\n{}",
        payload.text
    );
}

#[test]
fn converts_live_2026_code_blocks_with_language_tags_and_strips_chrome() {
    let rust_block = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_Code">
          <div data-testid="code-block" translate="no">
            <div data-suppress-highlight-to-ask="">
              <span>Rust</span>
              <div>
                <button aria-label="Download code" type="button" data-testid="download-code-button">
                  <span aria-hidden="true">arrow_circle_down</span>
                </button>
                <button aria-label="Copy code" type="button" data-testid="gem-copy-button">
                  <span aria-hidden="true">content_copy</span>
                </button>
              </div>
            </div>
            <div dir="ltr" role="presentation">
              <div role="region" aria-label="Rust">
                <pre dir="ltr"><code data-testid="code-content"><span>fn</span> <span>main</span>() {
    <span>let</span> <span>a</span> = <span>1</span>;
    <span>println!</span>(<span>"{}"</span>, a);
}
</code></pre>
              </div>
            </div>
          </div>
        </div>
    "#;

    let ps_block = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_Code">
          <div data-testid="code-block" translate="no">
            <div data-suppress-highlight-to-ask="">
              <span>PowerShell</span>
              <div>
                <button aria-label="Download code" type="button" data-testid="download-code-button"><span>arrow_circle_down</span></button>
                <button aria-label="Copy code" type="button" data-testid="gem-copy-button"><span>content_copy</span></button>
              </div>
            </div>
            <div dir="ltr" role="presentation">
              <div role="region" aria-label="PowerShell">
                <pre dir="ltr"><code data-testid="code-content">$name = "PowerShell"
Write-Output "Hello, $name"
</code></pre>
              </div>
            </div>
          </div>
        </div>
    "#;

    let rust_md = html_to_markdown(rust_block);
    assert_eq!(
        rust_md,
        "```rust\nfn main() {\n    let a = 1;\n    println!(\"{}\", a);\n}\n```"
    );
    assert!(!rust_md.contains("Copy code"));
    assert!(!rust_md.contains("Download code"));
    assert!(!rust_md.contains("content_copy"));
    assert!(!rust_md.contains("arrow_circle_down"));

    let ps_md = html_to_markdown(ps_block);
    assert_eq!(
        ps_md,
        "```powershell\n$name = \"PowerShell\"\nWrite-Output \"Hello, $name\"\n```"
    );
}

#[test]
fn converts_live_2026_three_level_nested_lists_with_commonmark_indent() {
    let html = r#"
        <div>
          <ul dir="ltr">
            <li>
              <div aria-hidden="true" data-hide-from-message-actions=""><svg></svg></div>
              <div>
                <div><p dir="ltr"><span><b>第一层</b>（无序列表）</span></p></div>
                <div>
                  <ol start="1" dir="ltr">
                    <li>
                      <div data-hide-from-message-actions=""><span>1.</span></div>
                      <div>
                        <div><p dir="ltr"><span><b>第二层</b>（有序列表），执行 <code dir="ltr">cargo build</code></span></p></div>
                        <div>
                          <ul dir="ltr">
                            <li>
                              <div aria-hidden="true" data-hide-from-message-actions=""><svg></svg></div>
                              <div>
                                <div><p dir="ltr"><span>第三层（无序列表），输出 <code dir="ltr">target/debug</code></span></p></div>
                              </div>
                            </li>
                          </ul>
                        </div>
                      </div>
                    </li>
                  </ol>
                </div>
              </div>
            </li>
          </ul>
        </div>
    "#;

    let md = html_to_markdown(html);
    let expected = "- **第一层**（无序列表）\n  1. **第二层**（有序列表），执行 `cargo build`\n     - 第三层（无序列表），输出 `target/debug`";
    assert_eq!(md, expected);
}

#[test]
fn converts_live_2026_inline_and_block_latex_math_cleanly() {
    let inline_html = r#"
        <p dir="ltr"><span>行内公式：<span class="math-inline" data-math="E = mc^2" dir="ltr" translate="no"><span class="katex"><span class="katex-mathml"><math xmlns="http://www.w3.org/1998/Math/MathML"><semantics><mrow><mi>E</mi><mo>=</mo><mi>m</mi><msup><mi>c</mi><mn>2</mn></msup></mrow><annotation encoding="application/x-tex">E = mc^2</annotation></semantics></math></span><span aria-hidden="true" class="katex-html">E=mc2</span></span></span></span></p>
    "#;
    assert_eq!(html_to_markdown(inline_html), "行内公式：$E = mc^2$");

    let block_html = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_LatexBlock">
          <div class="math-block" data-math="\sum_{i=1}^{n} i = \frac{n(n+1)}{2}" dir="ltr" translate="no">
            <span class="katex-display"><span class="katex"><span class="katex-mathml"><math display="block"><semantics><mrow>bad</mrow><annotation encoding="application/x-tex">\sum_{i=1}^{n} i = \frac{n(n+1)}{2}</annotation></semantics></math></span><span aria-hidden="true" class="katex-html">bad</span></span></span>
          </div>
        </div>
    "#;
    assert_eq!(
        html_to_markdown(block_html),
        "$$\n\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}\n$$"
    );

    // Fallback when data-math is absent: extract from KaTeX <annotation encoding="application/x-tex">
    let katex_only = r#"
        <p>Formula: <span class="katex"><span class="katex-mathml"><math><semantics><mrow><mi>a</mi><mo>+</mo><mi>b</mi></mrow><annotation encoding="application/x-tex">a + b</annotation></semantics></math></span><span aria-hidden="true" class="katex-html">a+b</span></span></p>
    "#;
    assert_eq!(html_to_markdown(katex_only), "Formula: $a + b$");
}

#[test]
fn mock_acp_injects_workspace_context_only_on_first_turn() {
    let tmp = TempDir::new().unwrap();
    let wc_path = tmp.path().join("workspace-contexts.json");
    std::fs::write(
        &wc_path,
        r#"{
            "rules": [
                {
                    "path": "D:\\Work\\TargetRepo",
                    "prefix": "[CTX_MARKER_V03]",
                    "include_cwd": false
                }
            ]
        }"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");
    let mut child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "--acp",
            "--mock",
            "--data-dir",
            &tmp.path().to_string_lossy(),
            "--workspace-contexts",
            &wc_path.to_string_lossy(),
        ])
        .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gemini-web-acp --mock");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let send_and_collect =
        |stdin: &mut std::process::ChildStdin,
         reader: &mut BufReader<std::process::ChildStdout>,
         req: Value,
         expected_id: i64|
         -> (Value, Vec<String>) {
            writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
            stdin.flush().unwrap();
            let mut chunks = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "unexpected EOF waiting for id {}", expected_id);
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                if msg.get("id").and_then(|v| v.as_i64()) == Some(expected_id) {
                    return (msg, chunks);
                }
                if msg.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                    if msg["params"]["update"]["sessionUpdate"].as_str()
                        == Some("agent_message_chunk")
                    {
                        if let Some(t) = msg["params"]["update"]["content"]["text"].as_str() {
                            chunks.push(t.to_string());
                        }
                    }
                }
            }
        };

    // 1. Initialize
    let (init_resp, _) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        1,
    );
    assert_eq!(
        init_resp["result"]["agentInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    // 2. Matching session
    let (new_resp, _) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"D:\\Work\\TargetRepo\\crate"}}),
        2,
    );
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // 3. Turn 1 -> must include workspace prefix
    let (t1_resp, t1_chunks) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"first turn msg"}]}}),
        3,
    );
    assert_eq!(t1_resp["result"]["stopReason"], "end_turn");
    let t1_text = t1_chunks.concat();
    assert!(
        t1_text.contains("[CTX_MARKER_V03]"),
        "turn 1 should inject workspace prefix, got:\n{}",
        t1_text
    );

    // 4. Turn 2 on SAME session -> must NOT re-inject workspace prefix
    let (t2_resp, t2_chunks) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"second turn msg"}]}}),
        4,
    );
    assert_eq!(t2_resp["result"]["stopReason"], "end_turn");
    let t2_text = t2_chunks.concat();
    assert!(
        !t2_text.contains("[CTX_MARKER_V03]"),
        "turn 2 must NOT re-inject workspace prefix, got:\n{}",
        t2_text
    );
    assert!(
        t2_text.contains("second turn msg"),
        "turn 2 prompt missing, got:\n{}",
        t2_text
    );

    // 5. Non-matching session -> strict NO-OP
    let (other_resp, _) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":5,"method":"session/new","params":{"cwd":"D:\\Unrelated\\Folder"}}),
        5,
    );
    let other_sid = other_resp["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, other_chunks) = send_and_collect(
        &mut stdin,
        &mut reader,
        json!({"jsonrpc":"2.0","id":6,"method":"session/prompt","params":{"sessionId":other_sid,"prompt":[{"type":"text","text":"unrelated msg"}]}}),
        6,
    );
    let other_text = other_chunks.concat();
    assert!(
        !other_text.contains("[CTX_MARKER_V03]"),
        "unrelated cwd must not inject prefix, got:\n{}",
        other_text
    );
    assert!(other_text.contains("unrelated msg"));

    drop(stdin);
    let _ = child.wait();
}
