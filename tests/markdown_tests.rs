use gemini_web_acp::markdown::html_to_markdown;

#[test]
fn converts_headings_paragraphs_and_emphasis() {
    let html = r#"
        <h1>Main Title</h1>
        <p>Hello <strong>world</strong> and <em>Gemini</em> with <del>old</del> text.</p>
        <h3>Sub Section</h3>
        <p>Line one<br>Line two</p>
    "#;
    let md = html_to_markdown(html);
    assert!(md.contains("# Main Title"), "got:\n{}", md);
    assert!(
        md.contains("Hello **world** and *Gemini* with ~~old~~ text."),
        "got:\n{}",
        md
    );
    assert!(md.contains("### Sub Section"), "got:\n{}", md);
    assert!(md.contains("Line one\nLine two"), "got:\n{}", md);
}

#[test]
fn converts_fenced_code_blocks_and_strips_gemini_copy_chrome() {
    let html = r#"
        <code-block>
          <div class="code-block">
            <div class="code-block-decoration">
              <span>rust</span>
              <button class="copy-button">Copy code</button>
            </div>
            <pre><code class="language-rust">fn main() {
    println!("Hello &lt;world&gt; &amp; friends");
}</code></pre>
          </div>
        </code-block>
    "#;
    let md = html_to_markdown(html);
    assert!(md.contains("```rust\nfn main() {"), "got:\n{}", md);
    assert!(
        md.contains("println!(\"Hello <world> & friends\");"),
        "got:\n{}",
        md
    );
    assert!(!md.contains("Copy code"), "copy button text leaked:\n{}", md);
    assert!(md.ends_with("```"), "got:\n{}", md);
}

#[test]
fn converts_inline_code_including_backticks() {
    let html = r#"<p>Run <code>cargo test</code> or pass <code>`flag`</code>.</p>"#;
    let md = html_to_markdown(html);
    assert_eq!(md, "Run `cargo test` or pass `` `flag` ``.");
}

#[test]
fn converts_nested_unordered_and_ordered_lists() {
    let html = r#"
        <ul>
          <li>First item</li>
          <li>Second item
            <ol>
              <li>Sub one</li>
              <li>Sub two</li>
            </ol>
          </li>
        </ul>
    "#;
    let md = html_to_markdown(html);
    assert!(md.contains("- First item"), "got:\n{}", md);
    assert!(md.contains("- Second item"), "got:\n{}", md);
    assert!(md.contains("  1. Sub one"), "got:\n{}", md);
    assert!(md.contains("  2. Sub two"), "got:\n{}", md);
}

#[test]
fn converts_links_and_blockquotes() {
    let html = r#"
        <p>Visit <a href="https://gemini.google.com/app">Gemini Web</a> for details.</p>
        <blockquote><p>Quoted insight</p></blockquote>
    "#;
    let md = html_to_markdown(html);
    assert!(
        md.contains("Visit [Gemini Web](https://gemini.google.com/app) for details."),
        "got:\n{}",
        md
    );
    assert!(md.contains("> Quoted insight"), "got:\n{}", md);
}

#[test]
fn converts_gfm_tables() {
    let html = r#"
        <table>
          <thead>
            <tr><th>Model</th><th>Role</th></tr>
          </thead>
          <tbody>
            <tr><td>Helium</td><td>Everyday help</td></tr>
            <tr><td>Neon</td><td>Deeper analysis</td></tr>
            <tr><td>Carbon</td><td>Code &amp; complex work</td></tr>
          </tbody>
        </table>
    "#;
    let md = html_to_markdown(html);
    let expected = "| Model | Role |\n| --- | --- |\n| Helium | Everyday help |\n| Neon | Deeper analysis |\n| Carbon | Code & complex work |";
    assert_eq!(md, expected);
}

#[test]
fn strips_2026_gemini_web_followup_chips_action_bar_and_thinking_blocks() {
    let html = r#"
        <div data-testid="spark-thinking-steps">
          <button data-testid="spark-thinking-steps-header">
            <span>Gemini greeted the user and requested further instructions.</span>
            <span aria-hidden="true">keyboard_arrow_down</span>
          </button>
        </div>
        <div data-model-response-turn-id="r_8e6eb89fad780c08">
          <div>
            <p dir="ltr"><span>你好！有什么我可以帮你的？</span></p>
          </div>
          <div data-stream-block="assistant_boq_bard_application_ast_FollowUp">
            <div data-hide-from-message-actions="">
              <div data-testid="elicitation" data-variant="single">
                <h3>想继续聊聊你的 NAS 组装或者其他项目吗？</h3>
                <button type="button">
                  <span aria-hidden="true">prompt_suggestion</span>
                  <span>Yes</span>
                </button>
              </div>
            </div>
          </div>
        </div>
        <div aria-label="Response actions" data-testid="chat-response-action-bar" role="toolbar">
          <button aria-label="Good response"><span aria-hidden="true">thumb_up</span></button>
          <button aria-label="Copy response"><span aria-hidden="true">content_copy</span></button>
        </div>
    "#;
    let md = html_to_markdown(html);
    assert_eq!(md, "你好！有什么我可以帮你的？");
}

#[test]
fn preserves_inline_whitespace_and_prevents_quadruple_asterisk_artifacts() {
    // 1. Real Gemini Web 2026 intro paragraph with <b> tags
    let html1 = r#"<p dir="ltr"><span>当前 <b>Http Only Sandbox Bridge</b> 共注册了 <b>7 个节点</b>，其中 <b>3 个在线</b>、<b>4 个离线</b>：</span></p>"#;
    assert_eq!(
        html_to_markdown(html1),
        "当前 **Http Only Sandbox Bridge** 共注册了 **7 个节点**，其中 **3 个在线**、**4 个离线**："
    );

    // 2. Adjacent bold spans with leading/trailing spaces inside tags must preserve spaces and never produce ****
    let html2 = r#"<p>当前 <b>Http</b><b> Only</b><b> Sandbox</b><b> Bridge</b> 共注册了 <b>7</b><b> 个</b>节点，其中 <b>3 </b><b>个</b>在线</p>"#;
    let md2 = html_to_markdown(html2);
    assert!(!md2.contains("****"), "must not contain ****: {}", md2);
    assert_eq!(
        md2,
        "当前 **Http** **Only** **Sandbox** **Bridge** 共注册了 **7** **个**节点，其中 **3** **个**在线"
    );

    // 3. Directly adjacent bold spans with no spaces merge cleanly instead of ****
    let html3 = r#"<p><b>7</b><b>个</b></p>"#;
    assert_eq!(html_to_markdown(html3), "**7个**");

    // 4. Adjacent span/code/strong nodes preserve whitespace
    let html4 = r#"<p><span>Node</span> <code>dorm-nas</code> <strong>online</strong></p>"#;
    assert_eq!(html_to_markdown(html4), "Node `dorm-nas` **online**");

    // 5. Exact live Turn 3 HTML from Gemini Web (CJK bold + parentheses/enumeration punctuation)
    let turn3 = r#"<p dir="ltr"><span>当前节点列表与刚才一致，共 <b>7 个节点</b>（<b>3 个在线</b>、<b>4 个离线</b>）：</span></p>"#;
    let md_t3 = html_to_markdown(turn3);
    assert!(!md_t3.contains("****"), "found **** in turn3: {:?}", md_t3);
    assert_eq!(
        md_t3,
        "当前节点列表与刚才一致，共 **7 个节点**（**3 个在线**、**4 个离线**）："
    );

    // 6. Live streaming data-stream-chunk spans + nested <b> tags must never emit ****
    let streamed_chunks = r#"<p><span><span data-stream-chunk="0">当前共 </span><span data-stream-chunk="1"><b>7</b></span><span data-stream-chunk="2"><b>个节点</b></span>（<b><b>3个在线</b></b>、<b>4个离线</b>）：</span></p>"#;
    let md_sc = html_to_markdown(streamed_chunks);
    assert!(!md_sc.contains("****"), "found **** in streamed chunks: {:?}", md_sc);
    assert_eq!(md_sc, "当前共 **7个节点**（**3个在线**、**4个离线**）：");

    // 7. CommonMark flanking guard when bold starts with CJK punctuation after a CJK char
    let punct_bold = r#"<p>共<b>（3个在线）</b>测试</p>"#;
    assert_eq!(html_to_markdown(punct_bold), "共 **（3个在线）**测试");
}

#[test]
fn converts_gemini_2026_multicolumn_table_with_nested_divs_code_emoji_and_pipes() {
    let html = r#"
        <div>
          <table>
            <thead>
              <tr>
                <th scope="col"><div><p dir="ltr"><span>节点 ID (<code>node_id</code>)</span></p></div><span aria-hidden="true" data-hide-from-message-actions=""></span></th>
                <th scope="col"><div><p dir="ltr"><span>状态</span></p></div></th>
                <th scope="col"><div><p dir="ltr"><span>环境 / 硬件</span></p></div></th>
                <th scope="col"><div><p dir="ltr"><span>默认目录</span></p></div></th>
                <th scope="col"><div><p dir="ltr"><span>Worker 版本</span></p></div></th>
                <th scope="col"><div><p dir="ltr"><span>最近心跳</span></p></div></th>
              </tr>
            </thead>
            <tbody>
              <tr>
                <td><div><p><span><code>ser867858595636</code></span></p></div></td>
                <td><div><p><span>🟢 在线</span></p></div></td>
                <td><div><p><span>Linux (<code>x86_64</code> | main)</span></p></div></td>
                <td><div><p><span><code>/root</code></span></p></div></td>
                <td><div><p><span><code>0.3.0</code></span></p></div></td>
                <td><div><p><span>6 秒前</span></p></div></td>
              </tr>
            </tbody>
          </table>
          <div data-hide-from-message-actions=""><button data-testid="table-more-options-button"><span aria-hidden="true">more_horiz</span></button></div>
        </div>
    "#;
    let md = html_to_markdown(html);
    assert!(!md.contains("more_horiz"), "table chrome leaked:\n{}", md);
    assert_eq!(
        md,
        "| 节点 ID (`node_id`) | 状态 | 环境 / 硬件 | 默认目录 | Worker 版本 | 最近心跳 |\n\
         | --- | --- | --- | --- | --- | --- |\n\
         | `ser867858595636` | 🟢 在线 | Linux (`x86_64` \\| main) | `/root` | `0.3.0` | 6 秒前 |"
    );
}

#[test]
fn optional_live_captured_blocks_verification() {
    let Ok(path) = std::env::var("GEMINI_WEB_ACP_LIVE_BLOCKS_JSON") else {
        return;
    };
    let raw = std::fs::read_to_string(&path).expect("read live blocks json");
    let blocks: Vec<String> = serde_json::from_str(&raw).expect("parse live blocks json");
    let mut sm = gemini_web_acp::state_machine::ResponseCaptureMachine::with_stable_polls(
        gemini_web_acp::config::DeliveryMode::Stream,
        2,
    );
    let mut streamed = String::new();
    // Simulate block-by-block arrival while generating
    for end in 1..=blocks.len() {
        let snap = gemini_web_acp::state_machine::DomSnapshot {
            is_generating: true,
            response_blocks_html: blocks[..end].to_vec(),
            ..Default::default()
        };
        if let gemini_web_acp::state_machine::StepOutcome::Continue(evs) = sm.step(&snap) {
            for e in evs {
                if let gemini_web_acp::state_machine::CaptureEvent::MessageChunk(s) = e {
                    streamed.push_str(&s);
                }
            }
        }
    }
    let settled = gemini_web_acp::state_machine::DomSnapshot {
        is_generating: false,
        response_blocks_html: blocks,
        ..Default::default()
    };
    let _ = sm.step(&settled);
    match sm.step(&settled) {
        gemini_web_acp::state_machine::StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            for e in events {
                if let gemini_web_acp::state_machine::CaptureEvent::MessageChunk(s) = e {
                    streamed.push_str(&s);
                }
            }
            assert_eq!(streamed, full_markdown, "streamed chunks must equal full markdown");
            assert!(!full_markdown.contains("****"), "found **** artifact");
            assert!(full_markdown.contains("Http Only Sandbox Bridge"));
            let table_lines: Vec<&str> = full_markdown
                .lines()
                .filter(|l| l.starts_with('|'))
                .collect();
            assert_eq!(table_lines.len(), 9, "expected header + separator + 7 data rows");
            println!("=== VERIFIED LIVE CONVERTED MARKDOWN ===\n{}\n=== END ===", full_markdown);
        }
        other => panic!("expected Done, got {:?}", other),
    }
}
