use gemini_web_acp::acp::{
    build_request_permission_params, parse_permission_outcome, PERM_OPTION_ALLOW_ALWAYS,
    PERM_OPTION_CANCEL, PERM_OPTION_CONFIRM, PERM_OPTION_SHOW_CHROME,
};
use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::{
    build_click_confirmation_button_expr, parse_confirmation_card_value, ConfirmationButtonAction,
};
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::state_machine::{
    detect_confirmation_card_from_html, strip_confirmation_card_html, CaptureEvent,
    ConfirmationCard, DomSnapshot, PermissionDecision, ResponseCaptureMachine, StepOutcome,
    DEFAULT_MAX_CONFIRMATION_PROMPTS,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

/// Modeled verbatim on the real 3-button Goofish MCP permission card captured from
/// live Gemini Web tab `https://gemini.google.com/app/ec805c41b87e98a9` (`data-card-style="draftApproval"`).
const LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML: &str = r#"
<section data-card-style="draftApproval" data-compact="false" data-test-id="confirmation-action-card">
  <div>
    <div>
      <h3 tabindex="-1">Goofish Mcp</h3>
    </div>
    <div>
      <div aria-expanded="false" data-test-id="confirmation-body-disclosure" role="button" tabindex="0">
        <div>
          <div dir="ltr">
            <p dir="ltr">要允许 Gemini 使用“<strong>parse xianyu item</strong>”吗？</p>
          </div>
        </div>
        <div aria-hidden="true">
          <span><span aria-hidden="true">keyboard_arrow_down</span></span>
        </div>
      </div>
      <div data-test-id="confirmation-inner-disclaimer">
        <div dir="ltr">
          <p dir="ltr">选择允许 Gemini 在此应用上执行操作，无需再询问。<a href="https://support.google.com/gemini?p=lm_task_permissions" rel="noopener noreferrer" target="_blank">查看权限</a></p>
        </div>
      </div>
    </div>
    <div data-test-id="confirmation-buttons-row">
      <div>
        <button type="button" data-test-id="confirmation-secondary-button-0"><span>不允许</span></button>
        <button type="button" data-test-id="confirmation-secondary-button-1"><span>允许一次</span></button>
        <button type="button" data-test-id="confirmation-primary-button-0"><span>始终允许</span></button>
      </div>
    </div>
  </div>
</section>
"#;

const LIVE_GOOFISH_3BTN_CARD_DISABLED_HTML: &str = r#"
<section data-card-style="draftApproval" data-compact="false" data-test-id="confirmation-action-card">
  <div>
    <div><h3>Goofish Mcp</h3></div>
    <div>
      <div aria-expanded="false" data-test-id="confirmation-body-disclosure" role="button" tabindex="0">
        <p dir="ltr">要允许 Gemini 使用“<strong>parse xianyu item</strong>”吗？</p>
      </div>
    </div>
    <div data-test-id="confirmation-buttons-row">
      <div>
        <button disabled="" type="button" data-test-id="confirmation-secondary-button-0" aria-disabled="true"><span>不允许</span></button>
        <button disabled="" type="button" data-test-id="confirmation-secondary-button-1" aria-disabled="true"><span>允许一次</span></button>
        <button disabled="" type="button" data-test-id="confirmation-primary-button-0" aria-disabled="true"><span>始终允许</span></button>
      </div>
    </div>
  </div>
</section>
"#;

const ENGLISH_3BTN_CARD_ACTIVE_HTML: &str = r#"
<section data-card-style="draftApproval" data-compact="false" data-test-id="confirmation-action-card">
  <div>
    <h3>Goofish Mcp</h3>
    <div data-test-id="confirmation-body-disclosure">
      <p>Allow Gemini to use "<strong>parse xianyu item</strong>"?</p>
    </div>
    <div data-test-id="confirmation-buttons-row">
      <button type="button" data-test-id="confirmation-secondary-button-0"><span>Don't allow</span></button>
      <button type="button" data-test-id="confirmation-secondary-button-1"><span>Allow once</span></button>
      <button type="button" data-test-id="confirmation-primary-button-0"><span>Always allow</span></button>
    </div>
  </div>
</section>
"#;

fn make_goofish_3btn_card(card_index: Option<usize>) -> ConfirmationCard {
    ConfirmationCard::new(
        "Goofish Mcp",
        "要允许 Gemini 使用“**parse xianyu item**”吗？",
        "允许一次",
        "不允许",
        Some("confirmation-secondary-button-1".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    )
    .with_allow_always(
        Some("始终允许".to_string()),
        Some("confirmation-primary-button-0".to_string()),
    )
    .with_card_index(card_index)
}

#[test]
fn consecutive_turns_with_identical_confirmation_cards_both_prompt_without_premature_done() {
    assert_eq!(DEFAULT_MAX_CONFIRMATION_PROMPTS, 20);

    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1)
        .with_post_confirm_grace_polls(4);

    let card_template = make_goofish_3btn_card(Some(0));

    // Turn 1: Card-only MCP permission turn (card HTML stripped -> empty response_blocks_html markdown,
    // completion_confirmed == Some(true) because action bar is visible).
    let turn1_snap = DomSnapshot {
        url: "https://gemini.google.com/app/ec805c41b87e98a9".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("r_9e7b91d2df34ac69".to_string()),
        response_blocks_html: vec![LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML.to_string()],
        active_confirmation_card: Some(card_template.clone()),
        ..Default::default()
    };

    match sm.step(&turn1_snap) {
        StepOutcome::ConfirmationRequired { events, card } => {
            assert!(events.is_empty());
            assert_eq!(card.title, "Goofish Mcp");
            assert_eq!(card.confirm_label, "允许一次");
            assert_eq!(card.allow_always_label.as_deref(), Some("始终允许"));
            assert_eq!(card.cancel_label, "不允许");
        }
        other => panic!("Turn 1 must trigger ConfirmationRequired, got {:?}", other),
    }

    // User clicks "允许一次" -> enter post-confirm wait
    sm.begin_post_confirmation_wait();

    // While Turn 1's card is still on screen for 2 polls, it MUST NOT re-prompt or settle prematurely
    for _ in 0..2 {
        assert_eq!(
            sm.step(&turn1_snap),
            StepOutcome::Continue(vec![]),
            "stale Turn 1 card must not re-prompt or settle prematurely"
        );
    }

    // Turn 2 opens with a NEW turn_id (`r_cfd84c80f8271eb0`) and an IDENTICAL-text Card #2!
    let turn2_snap = DomSnapshot {
        url: "https://gemini.google.com/app/ec805c41b87e98a9".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("r_cfd84c80f8271eb0".to_string()),
        response_blocks_html: vec![LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML.to_string()],
        active_confirmation_card: Some(card_template.clone()),
        ..Default::default()
    };

    match sm.step(&turn2_snap) {
        StepOutcome::ConfirmationRequired { events, card } => {
            assert!(events.is_empty());
            assert_eq!(card, card_template);
        }
        other => panic!(
            "Turn 2 with identical card MUST trigger ConfirmationRequired (not premature Done!), got {:?}",
            other
        ),
    }
    assert_eq!(sm.prompted_card_count(), 2);

    // User clicks "始终允许" -> enter post-confirm wait -> Turn 3 delivers the real answer!
    sm.begin_post_confirmation_wait();
    let turn3_answer = DomSnapshot {
        url: "https://gemini.google.com/app/ec805c41b87e98a9".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("r_581fc7b6a5a20cd4".to_string()),
        response_blocks_html: vec!["<p>已成功解析两条闲鱼商品链接！</p>".to_string()],
        active_confirmation_card: None,
        ..Default::default()
    };

    match sm.step(&turn3_answer) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "已成功解析两条闲鱼商品链接！".to_string()
                )]
            );
            assert_eq!(full_markdown, "已成功解析两条闲鱼商品链接！");
        }
        other => panic!("expected Done on Turn 3 answer, got {:?}", other),
    }
}

#[test]
fn same_turn_second_identical_card_instance_triggers_confirmation_required() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1)
        .with_post_confirm_grace_polls(4);

    let card_idx0 = make_goofish_3btn_card(Some(0));
    let card_idx1 = make_goofish_3btn_card(Some(1));
    assert_eq!(
        card_idx0.fingerprint, card_idx1.fingerprint,
        "base fingerprint is identical; card_index distinguishes instances in the same turn"
    );

    // Instance 0 in turn-same-1
    let snap0 = DomSnapshot {
        url: "https://gemini.google.com/app/same-turn".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-same-1".to_string()),
        active_confirmation_card: Some(card_idx0.clone()),
        ..Default::default()
    };
    assert!(matches!(
        sm.step(&snap0),
        StepOutcome::ConfirmationRequired { .. }
    ));

    sm.begin_post_confirmation_wait();

    // Same turn, same card index 0 -> still ignored (not re-prompted)
    assert_eq!(sm.step(&snap0), StepOutcome::Continue(vec![]));

    // Same turn, NEW card index 1 -> recognized as post-confirm change & prompts cleanly!
    let snap1 = DomSnapshot {
        active_confirmation_card: Some(card_idx1.clone()),
        ..snap0.clone()
    };
    match sm.step(&snap1) {
        StepOutcome::ConfirmationRequired { card, .. } => {
            assert_eq!(card.card_index, Some(1));
        }
        other => panic!(
            "same-turn second card instance (index 1) must trigger ConfirmationRequired, got {:?}",
            other
        ),
    }
    assert_eq!(sm.prompted_card_count(), 2);
}

#[test]
fn multi_call_mcp_workflow_exceeds_old_cap_of_5_up_to_20() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1)
        .with_post_confirm_grace_polls(4);

    for i in 0..12 {
        let snap = DomSnapshot {
            url: "https://gemini.google.com/app/multi-call".to_string(),
            is_generating: false,
            completion_confirmed: Some(true),
            turn_id: Some(format!("turn-{}", i)),
            active_confirmation_card: Some(make_goofish_3btn_card(Some(0))),
            ..Default::default()
        };
        assert!(
            matches!(sm.step(&snap), StepOutcome::ConfirmationRequired { .. }),
            "MCP call #{} must prompt cleanly under default cap of 20",
            i + 1
        );
        sm.begin_post_confirmation_wait();
    }
    assert_eq!(sm.prompted_card_count(), 12);
}

#[test]
fn three_button_mcp_card_html_detection_chinese_english_and_two_button_compat() {
    let selectors = SelectorsConfig::embedded_default().expect("embedded selectors");

    // 1. Disabled historical 3-button card -> MUST be ignored
    assert_eq!(
        detect_confirmation_card_from_html(LIVE_GOOFISH_3BTN_CARD_DISABLED_HTML, &selectors),
        None
    );

    // 2. Active Chinese 3-button Goofish MCP card
    let cn_card = detect_confirmation_card_from_html(LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML, &selectors)
        .expect("active 3-button Chinese MCP card should be detected");
    assert_eq!(cn_card.title, "Goofish Mcp");
    assert_eq!(cn_card.confirm_label, "允许一次");
    assert_eq!(
        cn_card.confirm_test_id.as_deref(),
        Some("confirmation-secondary-button-1")
    );
    assert_eq!(cn_card.allow_always_label.as_deref(), Some("始终允许"));
    assert_eq!(
        cn_card.allow_always_test_id.as_deref(),
        Some("confirmation-primary-button-0")
    );
    assert_eq!(cn_card.cancel_label, "不允许");
    assert_eq!(
        cn_card.cancel_test_id.as_deref(),
        Some("confirmation-secondary-button-0")
    );
    assert_eq!(cn_card.card_index, Some(0));
    assert!(
        cn_card.summary.contains("parse xianyu item"),
        "expected tool name in summary, got: {}",
        cn_card.summary
    );
    assert!(
        !cn_card.summary.contains("keyboard_arrow_down"),
        "aria-hidden chevron icon must not leak into summary: {}",
        cn_card.summary
    );

    // 3. Two cards in same turn HTML (card 0 disabled, card 1 active) -> card_index == Some(1)
    let two_cards_html = format!(
        "<div>{}{}</div>",
        LIVE_GOOFISH_3BTN_CARD_DISABLED_HTML, LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML
    );
    let second_card = detect_confirmation_card_from_html(&two_cards_html, &selectors)
        .expect("second active card in turn should be detected");
    assert_eq!(second_card.card_index, Some(1));

    // 4. Active English 3-button MCP card ("Don't allow" / "Allow once" / "Always allow")
    let en_card = detect_confirmation_card_from_html(ENGLISH_3BTN_CARD_ACTIVE_HTML, &selectors)
        .expect("active 3-button English MCP card should be detected");
    assert_eq!(en_card.confirm_label, "Allow once");
    assert_eq!(en_card.allow_always_label.as_deref(), Some("Always allow"));
    assert_eq!(en_card.cancel_label, "Don't allow");

    // 5. "不允许" NEVER false-matches confirm even if paired with an unrelated button
    let deny_only_html = r#"
    <section data-card-style="draftApproval" data-test-id="confirmation-action-card">
      <h3>Goofish Mcp</h3>
      <div data-test-id="confirmation-buttons-row">
        <button type="button"><span>不允许</span></button>
        <button type="button"><span>查看详情</span></button>
      </div>
    </section>
    "#;
    assert_eq!(
        detect_confirmation_card_from_html(deny_only_html, &selectors),
        None,
        "'不允许' must NEVER false-match confirm"
    );

    // 6. strip_confirmation_card_html removes data-card-style="draftApproval" cards cleanly
    let mixed = format!(
        "<div><p>前置说明</p>{}</div>",
        LIVE_GOOFISH_3BTN_CARD_ACTIVE_HTML
    );
    let stripped = strip_confirmation_card_html(&mixed);
    assert!(stripped.contains("前置说明"));
    assert!(!stripped.contains("Goofish Mcp"));
    assert!(!stripped.contains("parse xianyu item"));

    // 7. Browser JSON parser preserves allowAlwaysLabel, allowAlwaysTestId, and cardIndex
    let parsed = parse_confirmation_card_value(&json!({
        "title": "Goofish Mcp",
        "summaryHtml": "<p>要允许 Gemini 使用“<strong>parse xianyu item</strong>”吗？</p>",
        "summaryText": "要允许 Gemini 使用“parse xianyu item”吗？",
        "confirmLabel": "允许一次",
        "cancelLabel": "不允许",
        "allowAlwaysLabel": "始终允许",
        "confirmTestId": "confirmation-secondary-button-1",
        "cancelTestId": "confirmation-secondary-button-0",
        "allowAlwaysTestId": "confirmation-primary-button-0",
        "cardIndex": 2
    }))
    .expect("parse 3-button browser card JSON");
    assert_eq!(parsed.confirm_label, "允许一次");
    assert_eq!(parsed.allow_always_label.as_deref(), Some("始终允许"));
    assert_eq!(parsed.cancel_label, "不允许");
    assert_eq!(
        parsed.allow_always_test_id.as_deref(),
        Some("confirmation-primary-button-0")
    );
    assert_eq!(parsed.card_index, Some(2));
}

#[test]
fn acp_request_permission_emits_allow_always_for_3btn_and_omits_for_2btn() {
    // 3-button card -> 4 options including allow_always
    let card_3btn = make_goofish_3btn_card(Some(0));
    let params_3 = build_request_permission_params("sess-3btn", "tc-3btn", &card_3btn);
    let opts_3 = params_3["options"].as_array().expect("options array");
    assert_eq!(opts_3.len(), 4);
    assert_eq!(opts_3[0]["optionId"], PERM_OPTION_CONFIRM);
    assert_eq!(opts_3[0]["kind"], "allow_once");
    assert_eq!(opts_3[1]["optionId"], PERM_OPTION_ALLOW_ALWAYS);
    assert_eq!(opts_3[1]["kind"], "allow_always");
    assert_eq!(opts_3[2]["optionId"], PERM_OPTION_CANCEL);
    assert_eq!(opts_3[2]["kind"], "reject_once");
    assert_eq!(opts_3[3]["optionId"], PERM_OPTION_SHOW_CHROME);
    assert_eq!(opts_3[3]["kind"], "reject_once");

    // Outcome parsing maps allow_always -> PermissionDecision::AllowAlways
    assert_eq!(
        parse_permission_outcome(&json!({
            "outcome": { "outcome": "selected", "optionId": "allow_always" }
        })),
        PermissionDecision::AllowAlways
    );

    // 2-button card -> 3 options only (no allow_always)
    let card_2btn = ConfirmationCard::new(
        "Edit doc",
        "Update section 6",
        "Confirm",
        "Cancel",
        Some("confirmation-primary-button-0".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    );
    assert!(card_2btn.allow_always_label.is_none());
    let params_2 = build_request_permission_params("sess-2btn", "tc-2btn", &card_2btn);
    let opts_2 = params_2["options"].as_array().expect("options array");
    assert_eq!(opts_2.len(), 3);
    assert!(opts_2.iter().all(|o| o["optionId"] != PERM_OPTION_ALLOW_ALWAYS));
}

#[test]
fn click_confirmation_js_expression_targets_exact_button_for_each_action() {
    let selectors = SelectorsConfig::embedded_default().expect("embedded selectors");
    let card = make_goofish_3btn_card(Some(0));

    let js_confirm =
        build_click_confirmation_button_expr(&selectors, &card, ConfirmationButtonAction::Confirm)
            .expect("confirm js");
    assert!(js_confirm.contains(r#"const wantAction = "confirm";"#));
    assert!(js_confirm.contains(r#"const targetTestId = "confirmation-secondary-button-1";"#));
    assert!(js_confirm.contains(r#"("允许一次" || '')"#));

    let js_always = build_click_confirmation_button_expr(
        &selectors,
        &card,
        ConfirmationButtonAction::AllowAlways,
    )
    .expect("allow_always js");
    assert!(js_always.contains(r#"const wantAction = "allow_always";"#));
    assert!(js_always.contains(r#"const targetTestId = "confirmation-primary-button-0";"#));
    assert!(js_always.contains(r#"("始终允许" || '')"#));

    let js_cancel =
        build_click_confirmation_button_expr(&selectors, &card, ConfirmationButtonAction::Cancel)
            .expect("cancel js");
    assert!(js_cancel.contains(r#"const wantAction = "cancel";"#));
    assert!(js_cancel.contains(r#"const targetTestId = "confirmation-secondary-button-0";"#));
    assert!(js_cancel.contains(r#"("不允许" || '')"#));
}

struct MockClient {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
}

impl MockClient {
    fn spawn(data_dir: &Path) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("GEMINI_WEB_ACP_CDP_URL")
            .arg("--acp")
            .arg("--mock")
            .arg("--data-dir")
            .arg(data_dir)
            .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", "10")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn mock binary");
        let stdin = child.stdin.take().unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                            if tx.send(val).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        Self { child, stdin, rx }
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{}", serde_json::to_string(msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn read_until_id(&self, expected_id: u64, timeout: Duration) -> (Vec<Value>, Value) {
        let mut others = Vec::new();
        loop {
            let msg = self.rx.recv_timeout(timeout).expect("timeout waiting for id");
            if msg.get("method").is_none() && msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id)
            {
                return (others, msg);
            }
            others.push(msg);
        }
    }

    fn read_until_method(&self, expected_method: &str, timeout: Duration) -> (Vec<Value>, Value) {
        let mut others = Vec::new();
        loop {
            let msg = self
                .rx
                .recv_timeout(timeout)
                .expect("timeout waiting for method");
            if msg.get("method").and_then(|v| v.as_str()) == Some(expected_method) {
                return (others, msg);
            }
            others.push(msg);
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success());
    }
}

#[test]
fn acp_stdio_mock_3btn_allow_always_flow() {
    let tmp = TempDir::new().unwrap();
    let mut client = MockClient::spawn(tmp.path());
    let timeout = Duration::from_secs(5);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let _ = client.read_until_id(1, timeout);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": "." }
    }));
    let (_, new_resp) = client.read_until_id(2, timeout);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "[mock-confirm-3btn] parse xianyu item" }]
        }
    }));

    let (_, perm_req) = client.read_until_method("session/request_permission", timeout);
    let opts = perm_req["params"]["options"].as_array().unwrap();
    assert_eq!(opts.len(), 4);
    assert_eq!(opts[0]["optionId"], "confirm");
    assert_eq!(opts[0]["kind"], "allow_once");
    assert_eq!(opts[1]["optionId"], "allow_always");
    assert_eq!(opts[1]["kind"], "allow_always");
    assert_eq!(opts[2]["optionId"], "cancel");
    assert_eq!(opts[2]["kind"], "reject_once");
    assert_eq!(opts[3]["optionId"], "show_chrome");
    assert_eq!(opts[3]["kind"], "reject_once");

    // User selects allow_always
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": perm_req["id"],
        "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } }
    }));

    let (after_allow, resp) = client.read_until_id(3, timeout);
    assert_eq!(resp["result"]["stopReason"], "end_turn");
    assert!(after_allow.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_thought_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("已始终允许")
    }));

    client.shutdown();
}
