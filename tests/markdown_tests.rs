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
