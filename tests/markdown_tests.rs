use gemini_web_acp::markdown::{html_to_markdown, unwrap_google_links_in_markdown, unwrap_google_wrapped_url};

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


#[test]
fn unwraps_google_wrapped_orca_custom_schemes_and_nested_urls() {
    // Orca internal item links (plain and percent-encoded, www and apex, http and https)
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=item:15"),
        "item:15"
    );
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=item%3A16"),
        "item:16"
    );
    assert_eq!(
        unwrap_google_wrapped_url("http://www.google.com/search?q=item%3A42"),
        "item:42"
    );
    assert_eq!(
        unwrap_google_wrapped_url("https://google.com/search?hl=en&q=item:108&source=web"),
        "item:108"
    );

    // Custom URI schemes with ://
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=orca://workspace/item/15"),
        "orca://workspace/item/15"
    );
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=orca%3A%2F%2Fworkspace%2F15"),
        "orca://workspace/15"
    );
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=file:///C:/Users/Lee/doc.md"),
        "file:///C:/Users/Lee/doc.md"
    );
    assert_eq!(
        unwrap_google_wrapped_url(
            "https://www.google.com/search?q=file%3A%2F%2F%2Fhome%2Fuser%2Fnotes.txt"
        ),
        "file:///home/user/notes.txt"
    );
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=vscode://file/D:/repo/lib.rs:10"),
        "vscode://file/D:/repo/lib.rs:10"
    );

    // mailto:
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/search?q=mailto:alice@example.com"),
        "mailto:alice@example.com"
    );
    assert_eq!(
        unwrap_google_wrapped_url(
            "https://www.google.com/search?q=mailto%3Abob%40example.org%3Fsubject%3DHi"
        ),
        "mailto:bob@example.org?subject=Hi"
    );

    // Nested HTTP(S) URLs via /url and /search
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/url?q=https://github.com/foo/bar&sa=D"),
        "https://github.com/foo/bar"
    );
    assert_eq!(
        unwrap_google_wrapped_url(
            "https://google.com/url?url=https%3A%2F%2Fexample.com%2Fpath%3Fa%3D1%26b%3D2"
        ),
        "https://example.com/path?a=1&b=2"
    );
    assert_eq!(
        unwrap_google_wrapped_url(
            "https://www.google.com/search?q=https%3A%2F%2Fexample.com%2Fpath"
        ),
        "https://example.com/path"
    );
    // Literal '+' in /url redirect path is preserved intact
    assert_eq!(
        unwrap_google_wrapped_url("https://www.google.com/url?q=https://example.com/c++/docs"),
        "https://example.com/c++/docs"
    );
    // Doubly wrapped /url -> /search -> item:15
    assert_eq!(
        unwrap_google_wrapped_url(
            "https://www.google.com/url?q=https%3A%2F%2Fwww.google.com%2Fsearch%3Fq%3Ditem%253A15"
        ),
        "item:15"
    );
}

#[test]
fn preserves_legitimate_google_search_links_and_operators_untouched() {
    let unchanged_cases = [
        "https://www.google.com/search?q=rust+tokio",
        "https://www.google.com/search?q=site:github.com+orca",
        "https://www.google.com/search?q=site:github.com",
        "https://www.google.com/search?q=filetype:pdf+paper",
        "https://www.google.com/search?q=filetype:pdf",
        "https://www.google.com/search?q=inurl:https://example.com",
        "https://www.google.com/search?q=intitle:rust",
        "https://www.google.com/search?q=intext:gemini",
        "https://www.google.com/search?q=related:example.com",
        "https://www.google.com/search?q=cache:example.com",
        "https://www.google.com/search?q=define:serendipity",
        "https://www.google.com/search?q=info:example.com",
        "https://www.google.com/search?q=ext:rs",
        "https://www.google.com/search?q=before:2025-01-01",
        "https://www.google.com/search?q=after:2026-01-01",
        "https://www.google.com/search?q=stocks:GOOG",
        "https://www.google.com/search?q=weather:tokyo",
        "https://www.google.com/search?q=item:15+extra+words",
        "https://www.google.com/search?q=item%3A15+extra+words",
        "https://www.google.com/search?q=item:abc",
        "https://www.google.com/search?q=item:",
        "https://www.google.com/search?q=https%3A%2F%2Fexample.com%2Fpath+extra",
        "https://www.google.com/search?q=javascript:alert(1)",
        "https://www.google.com/search?q=mailto:not-an-email",
        "https://github.com/winstern1998-commits/gemini-web-acp",
        "item:15",
    ];

    for url in unchanged_cases {
        assert_eq!(
            unwrap_google_wrapped_url(url),
            url,
            "URL should remain untouched: {}",
            url
        );
    }
}

#[test]
fn html_to_markdown_unwraps_google_wrapped_anchor_hrefs_cleanly() {
    let html = r#"
        <p>See <a href="https://www.google.com/search?q=item:15">v0.8 release</a>,
        <a href="https://www.google.com/search?hl=en&amp;q=item%3A16">v0.8 PR</a>,
        <a href="https://www.google.com/url?q=https://github.com/foo/bar&amp;sa=D">GitHub</a>,
        and <a href="https://www.google.com/search?q=rust+tokio">Rust search</a>.</p>
        <p><a href="https://www.google.com/search?q=item:15">https://www.google.com/search?q=item:15</a></p>
        <p><a href="https://www.google.com/search?q=item%3A17"></a></p>
    "#;
    let md = html_to_markdown(html);
    assert!(md.contains("[v0.8 release](item:15)"), "got:\n{}", md);
    assert!(md.contains("[v0.8 PR](item:16)"), "got:\n{}", md);
    assert!(
        md.contains("[GitHub](https://github.com/foo/bar)"),
        "got:\n{}",
        md
    );
    assert!(
        md.contains("[Rust search](https://www.google.com/search?q=rust+tokio)"),
        "got:\n{}",
        md
    );
    assert!(md.contains("[item:15](item:15)"), "got:\n{}", md);
    assert!(md.contains("<item:17>"), "got:\n{}", md);
}

#[test]
fn markdown_link_unwrapper_preserves_code_blocks_and_inline_code() {
    let input = concat!(
        "Check [Item 15](https://www.google.com/search?q=item:15) and ",
        "[Item 16](https://www.google.com/search?q=item%3A16 \"title\") and ",
        "<https://www.google.com/search?q=item:17>.\n\n",
        "Keep [Search](https://www.google.com/search?q=rust+tokio) and ",
        "`[Code](https://www.google.com/search?q=item:15)`.\n\n",
        "```markdown\n",
        "[Inside Fence](https://www.google.com/search?q=item:15)\n",
        "```"
    );

    let out = unwrap_google_links_in_markdown(input);
    assert!(out.contains("[Item 15](item:15)"), "got:\n{}", out);
    assert!(out.contains("[Item 16](item:16 \"title\")"), "got:\n{}", out);
    assert!(out.contains("<item:17>"), "got:\n{}", out);
    assert!(
        out.contains("[Search](https://www.google.com/search?q=rust+tokio)"),
        "got:\n{}",
        out
    );
    assert!(
        out.contains("`[Code](https://www.google.com/search?q=item:15)`"),
        "inline code was altered:\n{}",
        out
    );
    assert!(
        out.contains("[Inside Fence](https://www.google.com/search?q=item:15)"),
        "fenced code block was altered:\n{}",
        out
    );
}

#[test]
fn streaming_block_diffing_emits_unwrapped_links_on_first_frame_with_zero_churn() {
    let mut sm = gemini_web_acp::state_machine::ResponseCaptureMachine::with_stable_polls(
        gemini_web_acp::config::DeliveryMode::Stream,
        2,
    );
    let block0 = r#"<p>Track <a href="https://www.google.com/search?q=item:15">Item 15</a> first.</p>"#
        .to_string();
    let block1 = r#"<p>Then <a href="https://www.google.com/search?q=item%3A16">Item 16</a> and <a href="https://www.google.com/search?q=rust+tokio">search</a>.</p>"#
        .to_string();

    let mut streamed = String::new();
    let snap1 = gemini_web_acp::state_machine::DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![block0.clone(), block1.clone()],
        ..Default::default()
    };
    if let gemini_web_acp::state_machine::StepOutcome::Continue(evs) = sm.step(&snap1) {
        for e in evs {
            if let gemini_web_acp::state_machine::CaptureEvent::MessageChunk(s) = e {
                // First emitted chunk must ALREADY be unwrapped before any diffing!
                assert!(!s.contains("google.com/search?q=item"), "leaked wrapped url: {}", s);
                assert!(s.contains("[Item 15](item:15)"), "expected unwrapped link: {}", s);
                streamed.push_str(&s);
            }
        }
    }
    assert!(!streamed.is_empty(), "expected block0 to be sealed and emitted");

    let settled = gemini_web_acp::state_machine::DomSnapshot {
        is_generating: false,
        response_blocks_html: vec![block0, block1],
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
            assert_eq!(streamed, full_markdown);
            assert_eq!(
                full_markdown,
                "Track [Item 15](item:15) first.\n\nThen [Item 16](item:16) and [search](https://www.google.com/search?q=rust+tokio)."
            );
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn unwrap_google_links_handles_multibyte_utf8_escape_without_panic() {
    let input = r"Check [a](foo\中) and [item](https://www.google.com/search?q=item:18) together.";
    let output = gemini_web_acp::markdown::unwrap_google_links_in_markdown(input);
    assert_eq!(output, r"Check [a](foo\中) and [item](item:18) together.");
}
