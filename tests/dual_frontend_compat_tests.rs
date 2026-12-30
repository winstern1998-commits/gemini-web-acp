use gemini_web_acp::gemini_web::{
    build_capture_dom_snapshot_expr, build_click_confirmation_button_expr,
    build_click_stop_button_expr, build_confirm_stop_cancel_dialog_expr,
    classify_stop_cancel_dialog_button, parse_snapshot_value, ConfirmationButtonAction,
    StopCancelDialogMatch, TurnBaseline,
};
use std::io::Write;
use std::process::{Command as StdCommand, Stdio};
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::state_machine::ConfirmationCard;

#[test]
fn embedded_and_defaulted_selectors_support_both_legacy_and_angular_thinking_doms() {
    let embedded = SelectorsConfig::embedded_default().expect("embedded selectors");
    let defaulted: SelectorsConfig = serde_json::from_str("{}").expect("defaulted selectors");

    for cfg in [&embedded, &defaulted] {
        // Fix #1: Legacy + newer Angular thinking selectors
        for req in [
            "[data-testid='spark-thinking-steps']",
            "spark-thinking-steps",
            ".spark-thinking-container",
        ] {
            assert!(
                cfg.thinking_container.iter().any(|s| s == req),
                "thinking_container missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-steps-header']",
            ".thinking-header",
        ] {
            assert!(
                cfg.thinking_heading.iter().any(|s| s == req),
                "thinking_heading missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-step']",
            ".steps-list .step-row",
            ".step-row",
        ] {
            assert!(
                cfg.thinking_steps.iter().any(|s| s == req),
                "thinking_steps missing {}",
                req
            );
        }
        for req in ["Complete", "Completed", "已完成", "完成"] {
            assert!(
                cfg.thinking_complete_markers.iter().any(|s| s == req),
                "thinking_complete_markers missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-steps']",
            "spark-thinking-steps",
            ".spark-thinking-container",
        ] {
            assert!(
                cfg.response_exclude_selectors.iter().any(|s| s == req),
                "response_exclude_selectors missing {}",
                req
            );
        }

        // Fix #3: Legacy + newer Angular confirmation card selectors
        for req in [
            "section[data-test-id='confirmation-action-card']",
            "[data-test-id='gem-banner-description-slot']",
            "[data-testid='gem-banner-description-slot']",
            ".v2-body-content:has(.button-row)",
            ".v2-body-content:has(.button-group)",
        ] {
            assert!(
                cfg.confirmation_card_containers.iter().any(|s| s == req),
                "confirmation_card_containers missing {}",
                req
            );
        }
        for req in [
            "[data-test-id='confirmation-buttons-row']",
            ".button-row",
            ".button-group",
        ] {
            assert!(
                cfg.confirmation_buttons_rows.iter().any(|s| s == req),
                "confirmation_buttons_rows missing {}",
                req
            );
        }
        // Scoped response exclusions: include new card containers, NEVER bare .button-row/.v2-body-content
        for req in [
            "[data-test-id='gem-banner-description-slot']",
            ".v2-body-content:has(.button-row)",
            ".v2-body-content:has(.button-group)",
        ] {
            assert!(
                cfg.response_exclude_selectors.iter().any(|s| s == req),
                "response_exclude_selectors missing scoped card exclusion {}",
                req
            );
        }
        assert!(
            !cfg.response_exclude_selectors
                .iter()
                .any(|s| s == ".v2-body-content" || s == ".button-row" || s == ".button-group"),
            "response_exclude_selectors must not exclude unscoped prose/generic classes"
        );
    }
}

#[test]
fn snapshot_js_includes_angular_thinking_and_confirmation_fallbacks_even_with_stale_override() {
    // Simulate an older user selectors.json override that only knows legacy selectors
    let mut stale = SelectorsConfig::embedded_default().expect("embedded selectors");
    stale.thinking_container = vec!["[data-testid='spark-thinking-steps']".to_string()];
    stale.thinking_heading = vec!["[data-testid='spark-thinking-steps-header']".to_string()];
    stale.thinking_steps = vec!["[data-testid='spark-thinking-step']".to_string()];
    stale.thinking_complete_markers = vec!["Complete".to_string()];
    stale.response_exclude_selectors = vec!["[data-testid='spark-thinking-steps']".to_string()];
    stale.confirmation_card_containers =
        vec!["section[data-test-id='confirmation-action-card']".to_string()];

    let js = build_capture_dom_snapshot_expr(&stale, &TurnBaseline::default())
        .expect("snapshot expr");

    // Fix #1 fallbacks + mat-icon detection + .done + .step-text
    for needle in [
        "spark-thinking-steps",
        ".spark-thinking-container",
        ".thinking-header",
        "classList.contains('done')",
        ".steps-list .step-row",
        ".step-row",
        ".step-text",
        "已完成",
        "'build'",
        "'handyman'",
        "'construction'",
        "'extension'",
        "'check_circle'",
        "'check_circle_outline'",
        "'task_alt'",
        "TOOL_CALL",
        "[Tool] ",
    ] {
        assert!(
            js.contains(needle),
            "snapshot JS missing Fix #1 token: {}",
            needle
        );
    }

    // Fix #3 fallbacks for Angular MCP permission card
    for needle in [
        "[data-test-id='gem-banner-description-slot']",
        "[data-testid='gem-banner-description-slot']",
        ".v2-body-content:has(.button-row)",
        ".v2-body-content:has(.button-group)",
        "gem-button",
    ] {
        assert!(
            js.contains(needle),
            "snapshot JS missing Fix #3 token: {}",
            needle
        );
    }

    // Verify click_confirmation_button_expr also carries Fix #3 fallbacks for all 3 actions
    let card = ConfirmationCard::new(
        "Http Only Sandbox Bridge",
        "Let Gemini use write file?",
        "Allow once",
        "Don't allow",
        None,
        None,
    )
    .with_allow_always(Some("Always allow".to_string()), None);

    for action in [
        ConfirmationButtonAction::Confirm,
        ConfirmationButtonAction::AllowAlways,
        ConfirmationButtonAction::Cancel,
    ] {
        let click_js = build_click_confirmation_button_expr(&stale, &card, action)
            .expect("click confirmation expr");
        assert!(click_js.contains("[data-test-id='gem-banner-description-slot']"));
        assert!(click_js.contains(".v2-body-content:has(.button-row)"));
        assert!(click_js.contains("spark-thinking-steps"));
    }
}

#[test]
fn stop_cancel_dialog_classifier_handles_zh_and_en_confirm_vs_dismiss_and_delete_guards() {
    // Chinese cancel-response modal
    let zh_dialog = "要取消生成回答吗？ 不要 是，取消";
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "是，取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "是, 取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "确认取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "停止生成"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "不要"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "继续生成"),
        StopCancelDialogMatch::RejectedButton
    );

    // English cancel-response / stop-generating modal
    let en_dialog = "Cancel response? Keep going Yes, cancel";
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Yes, cancel"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Cancel response"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Stop generating?", "Stop generating"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Stop generating?", "Stop"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "No"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "No, keep going"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Keep going"),
        StopCancelDialogMatch::RejectedButton
    );

    // Strict guard against delete / destructive dialogs (Chinese & English)
    assert_eq!(
        classify_stop_cancel_dialog_button("Delete chat? This will permanently remove it.", "Delete"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("要删除此对话吗？ 取消 删除", "删除"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("要删除此对话吗？ 取消 删除", "是，取消"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Confirm action", "Delete"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Confirm action", "删除"),
        StopCancelDialogMatch::RejectedButton
    );

    // Unrelated modal with bare "Stop" without stop-generating context should NOT trigger
    assert_eq!(
        classify_stop_cancel_dialog_button("Notification settings", "Stop"),
        StopCancelDialogMatch::NotMatched
    );
}

#[test]
fn stop_button_and_confirm_dialog_js_expressions_contain_required_selectors_and_guards() {
    let cfg = SelectorsConfig::embedded_default().expect("embedded selectors");
    let stop_js = build_click_stop_button_expr(&cfg).expect("stop expr");
    assert!(stop_js.contains("stop_button"));

    let confirm_js = build_confirm_stop_cancel_dialog_expr();
    for needle in [
        "[role='dialog']",
        "[role='alertdialog']",
        "mat-dialog-container",
        ".mdc-dialog--open",
        "是,取消",
        "yes,cancel",
        "cancel response",
        "stop generating",
        "不要",
        "keep going",
        "删除",
        "delete",
    ] {
        assert!(
            confirm_js.contains(needle),
            "stop cancel confirm JS missing: {}",
            needle
        );
    }
}
#[test]
fn angular_thinking_header_with_aria_hidden_span_falls_back_to_aria_label() {
    let cfg = SelectorsConfig::embedded_default().expect("embedded selectors");
    let snap_js = build_capture_dom_snapshot_expr(&cfg, &TurnBaseline::default())
        .expect("snapshot expr");

    assert!(
        snap_js.contains("getAttribute('aria-label')"),
        "snapshot JS must include aria-label fallback for thoughtHeading"
    );

    // Execute the real generated snapshot JS against a minimal DOM mock of the newer Angular
    // <spark-thinking-steps> structure where .thinking-header marks its inner <span class="gds-body-l">
    // with aria-hidden="true" and puts the visible heading in aria-label="...".
    let harness = format!(
        r#"
class FakeNode {{
    constructor(tag, attrs = {{}}, text = '', children = []) {{
        this.tagName = tag.toUpperCase();
        this.nodeType = 1;
        this.attrs = Object.assign({{}}, attrs);
        this._text = text;
        this.children = [];
        this.parentElement = null;
        for (const ch of children) this.appendChild(ch);
        this.classList = {{
            contains: (cls) => (this.attrs.class || '').split(/\s+/).includes(cls)
        }};
    }}
    appendChild(ch) {{
        ch.parentElement = this;
        this.children.push(ch);
        return ch;
    }}
    get childNodes() {{ return this.children; }}
    get innerText() {{
        if (this.children.length === 0) return this._text;
        return this._text + this.children.map(c => c.innerText).join(' ');
    }}
    get textContent() {{ return this.innerText; }}
    get innerHTML() {{ return ''; }}
    get outerHTML() {{ return ''; }}
    hasAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this.attrs, k); }}
    getAttribute(k) {{ return this.hasAttribute(k) ? this.attrs[k] : null; }}
    setAttribute(k, v) {{ this.attrs[k] = String(v); }}
    remove() {{
        if (!this.parentElement) return;
        const idx = this.parentElement.children.indexOf(this);
        if (idx >= 0) this.parentElement.children.splice(idx, 1);
        this.parentElement = null;
    }}
    cloneNode(deep) {{
        const c = new FakeNode(this.tagName, this.attrs, this._text, []);
        if (deep) {{
            for (const ch of this.children) c.appendChild(ch.cloneNode(true));
        }}
        return c;
    }}
    getBoundingClientRect() {{ return {{ width: 100, height: 20 }}; }}
    matches(sel) {{
        for (const rawPart of sel.split(',')) {{
            const part = rawPart.trim();
            if (!part) continue;
            if (part === this.tagName.toLowerCase()) return true;
            if (part.startsWith('.') && !part.includes(' ') && !part.includes(':')) {{
                if (this.classList.contains(part.slice(1))) return true;
            }}
            if (part === "[aria-hidden='true']" && this.getAttribute('aria-hidden') === 'true') return true;
            if (part === '.steps-list .step-row') {{
                if (this.classList.contains('step-row') && this.closest('.steps-list')) return true;
            }}
        }}
        return false;
    }}
    closest(sel) {{
        let cur = this;
        while (cur) {{
            if (cur.matches(sel)) return cur;
            cur = cur.parentElement;
        }}
        return null;
    }}
    querySelectorAll(sel) {{
        const out = [];
        const walk = (node) => {{
            for (const ch of node.children) {{
                if (ch.matches(sel)) out.push(ch);
                walk(ch);
            }}
        }};
        walk(this);
        return out;
    }}
    querySelector(sel) {{
        return this.querySelectorAll(sel)[0] || null;
    }}
}}

function runCase(headerClasses, ariaLabel, includeCompleteStep) {{
    const header = new FakeNode('div', {{
        role: 'button',
        class: headerClasses,
        'aria-label': ariaLabel
    }}, '', [
        new FakeNode('span', {{ class: 'gds-body-l', 'aria-hidden': 'true' }}, ariaLabel),
        new FakeNode('mat-icon', {{ fonticon: 'keyboard_arrow_down' }}, 'keyboard_arrow_down')
    ]);

    const stepRows = [
        new FakeNode('div', {{ class: 'step-row' }}, '', [
            new FakeNode('mat-icon', {{ fonticon: 'build' }}, 'build'),
            new FakeNode('div', {{ class: 'step-text' }}, 'Reading selectors.json')
        ]),
        new FakeNode('div', {{ class: 'step-row' }}, '', [
            new FakeNode('div', {{ class: 'step-text' }}, 'Analyzing DOM structure')
        ])
    ];
    if (includeCompleteStep) {{
        stepRows.push(new FakeNode('div', {{ class: 'step-row' }}, '', [
            new FakeNode('mat-icon', {{ fonticon: 'check_circle' }}, 'check_circle'),
            new FakeNode('div', {{ class: 'step-text' }}, '已完成')
        ]));
    }}

    const stepsList = new FakeNode('div', {{ class: 'steps-list' }}, '', stepRows);
    const container = new FakeNode('div', {{ class: 'spark-thinking-container' }}, '', [header, stepsList]);
    const spark = new FakeNode('spark-thinking-steps', {{}}, '', [container]);
    const modelResp = new FakeNode('model-response', {{}}, '', [spark]);
    const body = new FakeNode('body', {{}}, '', [modelResp]);

    globalThis.window = {{
        location: {{ href: 'https://gemini.google.com/app/test123' }},
        getComputedStyle: () => ({{ display: 'block', visibility: 'visible', opacity: '1' }})
    }};
    globalThis.document = {{
        body,
        createElement: (t) => new FakeNode(t),
        querySelectorAll: (s) => body.querySelectorAll(s),
        querySelector: (s) => body.querySelector(s)
    }};

    return {snap_js};
}}

const doneRes = runCase('thinking-header done', '正在深入思考…', true);
const activeRes = runCase('thinking-header', 'Thinking through your request...', false);
console.log(JSON.stringify({{ doneRes, activeRes }}));
"#,
        snap_js = snap_js
    );

    let mut child = StdCommand::new("node")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node should be available to execute snapshot JS regression test");
    child
        .stdin
        .take()
        .expect("node stdin")
        .write_all(harness.as_bytes())
        .expect("write harness to node stdin");
    let output = child.wait_with_output().expect("wait for node");
    assert!(
        output.status.success(),
        "node execution failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON from node harness");
    let done_snap = parse_snapshot_value(&parsed["doneRes"]);
    assert_eq!(done_snap.thought_heading.as_deref(), Some("正在深入思考…"));
    assert!(done_snap.thought_complete);
    assert_eq!(
        done_snap.thought_items,
        vec![
            "[Tool] Reading selectors.json".to_string(),
            "Analyzing DOM structure".to_string(),
        ]
    );

    let active_snap = parse_snapshot_value(&parsed["activeRes"]);
    assert_eq!(
        active_snap.thought_heading.as_deref(),
        Some("Thinking through your request...")
    );
    assert!(!active_snap.thought_complete);
    assert_eq!(
        active_snap.thought_items,
        vec![
            "[Tool] Reading selectors.json".to_string(),
            "Analyzing DOM structure".to_string(),
        ]
    );
}
