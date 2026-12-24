use gemini_web_acp::acp::{
    build_request_permission_params, parse_permission_outcome, PendingResponseRegistry,
    PERM_OPTION_CANCEL, PERM_OPTION_CONFIRM, PERM_OPTION_SHOW_CHROME,
};
use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::parse_confirmation_card_value;
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::state_machine::{
    detect_confirmation_card_from_html, strip_confirmation_card_html, CaptureEvent,
    ConfirmationCard, DomSnapshot, PermissionDecision, ResponseCaptureMachine, StepOutcome,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

/// Real captured HTML from live Gemini Web tab `https://gemini.google.com/app/53ae22b3e4562b43`
/// (section[0]: historical/disabled Google Docs confirmation card).
const LIVE_DISABLED_CONFIRMATION_CARD_HTML: &str = r#"
<section data-card-style="permission" data-compact="false" data-test-id="confirmation-action-card">
  <div>
    <div>
      <img width="20" height="20" alt="" aria-hidden="true" src="https://www.gstatic.com/images/branding/productlogos/docs_2026/v2/web-96dp/logo_docs_2026_color_2x_web_96dp.png">
      <h3 tabindex="-1">Suggested edits to shared document (changes attributed to you)</h3>
    </div>
    <div>
      <div data-test-id="confirmation-body">
        <div dir="ltr">
          <p dir="ltr"><a href="https://docs.google.com/document/d/1x8Wn_LQxfQCiOuSG0WKj40FH6bZXEg0Bbmg5GP1LtSQ/edit" rel="noopener noreferrer" target="_blank">Gemini 桥接自治模式标准化操作流程（SOP）</a></p>
          <ol dir="ltr">
            <li><span dir="ltr"><strong>补充核心架构说明</strong>：在“二、核心架构”末尾新增 <code dir="ltr">gemini-web-acp</code> 作为可选的 Orca 本地 Agent 接入方式。</span></li>
            <li><span dir="ltr"><strong>新增第六节 Orca 接入指南</strong>：在文档末尾追加“六、进阶：通过 gemini-web-acp 接入 Orca（v0.6.1）”。</span></li>
          </ol>
        </div>
      </div>
    </div>
    <div data-test-id="confirmation-buttons-row">
      <div>
        <button disabled="" type="button" data-test-id="confirmation-secondary-button-0" aria-disabled="true"><span>Cancel</span></button>
        <button disabled="" type="button" data-test-id="confirmation-primary-button-0" aria-disabled="true"><span>Confirm</span></button>
      </div>
    </div>
  </div>
</section>
"#;

/// Real captured HTML from live Gemini Web tab `https://gemini.google.com/app/53ae22b3e4562b43`
/// (section[1]: ordinary single follow-up chip `Yes`).
const LIVE_FOLLOWUP_ELICITATION_YES_HTML: &str = r#"
<div data-testid="elicitation" data-variant="single">
  <h3 dir="ltr">需要我重新发起一次 Google Doc 写入请求（方便你在 Chrome 里点确认）吗？</h3>
  <div>
    <button type="button"><span aria-hidden="true">prompt_suggestion</span><span>Yes</span></button>
  </div>
</div>
"#;

struct AsyncRpcClient {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
}

impl AsyncRpcClient {
    fn spawn(data_dir: &Path, mock_delay_ms: u64) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.arg("--acp")
            .arg("--approval-mode")
            .arg("default")
            .arg("--mock")
            .arg("--data-dir")
            .arg(data_dir)
            .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", mock_delay_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("failed to spawn gemini-web-acp");
        let stdin = child.stdin.take().unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();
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
                        let val: Value = serde_json::from_str(trimmed).unwrap_or_else(|e| {
                            panic!("stdout emitted non-JSON line ({}): {:?}", e, line);
                        });
                        if tx.send(val).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Self { child, stdin, rx }
    }

    fn send(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        writeln!(self.stdin, "{}", line).expect("write to stdin");
        self.stdin.flush().expect("flush stdin");
    }

    fn recv_timeout(&self, timeout: Duration) -> Value {
        self.rx
            .recv_timeout(timeout)
            .unwrap_or_else(|e| panic!("timed out waiting for JSON-RPC message: {}", e))
    }

    fn read_until_response_id(&self, expected_id: u64, timeout: Duration) -> (Vec<Value>, Value) {
        let mut others = Vec::new();
        loop {
            let msg = self.recv_timeout(timeout);
            if msg.get("method").is_none()
                && msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id)
            {
                return (others, msg);
            }
            others.push(msg);
        }
    }

    fn read_until_method(&self, expected_method: &str, timeout: Duration) -> (Vec<Value>, Value) {
        let mut others = Vec::new();
        loop {
            let msg = self.recv_timeout(timeout);
            if msg.get("method").and_then(|v| v.as_str()) == Some(expected_method) {
                return (others, msg);
            }
            others.push(msg);
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {:?}", status);
    }
}

#[test]
fn bidirectional_pending_response_registry_and_orca_schema_matching() {
    let mut reg = PendingResponseRegistry::default();
    assert!(reg.is_empty());

    // Register string and numeric IDs
    let id_str = json!("perm-1");
    let id_num = json!(42);
    let rx_str = reg.register(&id_str).expect("register string id");
    let rx_num = reg.register(&id_num).expect("register numeric id");
    assert_eq!(reg.len(), 2);

    // Resolve string ID with Orca's exact `selected` outcome
    assert!(reg.resolve(
        &id_str,
        Ok(json!({ "outcome": { "outcome": "selected", "optionId": "confirm" } }))
    ));
    let res_str = rx_str.blocking_recv().unwrap().unwrap();
    assert_eq!(parse_permission_outcome(&res_str), PermissionDecision::Confirm);
    assert_eq!(reg.len(), 1);

    // Late/duplicate resolution returns false cleanly
    assert!(!reg.resolve(&id_str, Ok(json!({}))));

    // Remove pending entry on cancellation -> drops sender, unblocking waiter cleanly
    assert!(reg.remove(&id_num));
    assert!(reg.is_empty());
    assert!(rx_num.blocking_recv().is_err());

    // Outcome parsing edge cases
    assert_eq!(
        parse_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "cancel" } })),
        PermissionDecision::Cancel
    );
    assert_eq!(
        parse_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "show_chrome" } })),
        PermissionDecision::ShowChrome
    );
    assert_eq!(
        parse_permission_outcome(&json!({ "outcome": { "outcome": "cancelled" } })),
        PermissionDecision::Cancelled
    );
    assert_eq!(
        parse_permission_outcome(&json!({ "unexpected": true })),
        PermissionDecision::Cancelled
    );

    // Verify outbound `session/request_permission` params strictly match Orca's RequestPermissionRequestSchema
    let card = ConfirmationCard::new(
        "Suggested edits to shared document (changes attributed to you)",
        "Update section 6 of SOP doc",
        "Confirm",
        "Cancel",
        Some("confirmation-primary-button-0".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    );
    let params = build_request_permission_params("sess-123", "confirm-abc", &card);
    assert_eq!(params["sessionId"], "sess-123");
    assert_eq!(params["toolCall"]["toolCallId"], "confirm-abc");
    assert_eq!(
        params["toolCall"]["title"],
        "Suggested edits to shared document (changes attributed to you)"
    );
    assert_eq!(params["toolCall"]["kind"], "edit");
    assert_eq!(params["toolCall"]["status"], "pending");
    assert_eq!(
        params["toolCall"]["rawInput"]["summary"],
        "Update section 6 of SOP doc"
    );
    assert_eq!(
        params["toolCall"]["content"][0]["type"],
        "content"
    );
    assert_eq!(
        params["toolCall"]["content"][0]["content"]["type"],
        "text"
    );
    let options = params["options"].as_array().expect("options array");
    assert_eq!(options.len(), 3);
    assert_eq!(options[0]["optionId"], PERM_OPTION_CONFIRM);
    assert_eq!(options[0]["kind"], "allow_once");
    assert_eq!(options[1]["optionId"], PERM_OPTION_CANCEL);
    assert_eq!(options[1]["kind"], "reject_once");
    assert_eq!(options[2]["optionId"], PERM_OPTION_SHOW_CHROME);
    assert_eq!(options[2]["kind"], "reject_once");
}

#[test]
fn real_dom_calibrated_confirmation_card_detection() {
    let selectors = SelectorsConfig::embedded_default().expect("embedded selectors");

    // 1. Live captured DISABLED card from 53ae22b3e4562b43 -> MUST be ignored!
    assert_eq!(
        detect_confirmation_card_from_html(LIVE_DISABLED_CONFIRMATION_CARD_HTML, &selectors),
        None,
        "historical disabled [Cancel][Confirm] card must NOT trigger"
    );

    // 2. Live captured single `Yes` follow-up chip from 53ae22b3e4562b43 -> MUST be ignored!
    assert_eq!(
        detect_confirmation_card_from_html(LIVE_FOLLOWUP_ELICITATION_YES_HTML, &selectors),
        None,
        "ordinary follow-up chip 'Yes' must NOT trigger"
    );

    // 3. Active version of exact live card (enabled buttons) -> MUST match accurately!
    let active_live_html = LIVE_DISABLED_CONFIRMATION_CARD_HTML
        .replace(r#"disabled="" "#, "")
        .replace(r#" aria-disabled="true""#, "");
    let card = detect_confirmation_card_from_html(&active_live_html, &selectors)
        .expect("active live confirmation card should be detected");
    assert_eq!(
        card.title,
        "Suggested edits to shared document (changes attributed to you)"
    );
    assert_eq!(card.confirm_label, "Confirm");
    assert_eq!(card.cancel_label, "Cancel");
    assert_eq!(
        card.confirm_test_id.as_deref(),
        Some("confirmation-primary-button-0")
    );
    assert_eq!(
        card.cancel_test_id.as_deref(),
        Some("confirmation-secondary-button-0")
    );
    assert!(
        card.summary
            .contains("Gemini 桥接自治模式标准化操作流程（SOP）"),
        "expected doc title in summary: {}",
        card.summary
    );
    assert!(
        card.summary.contains("补充核心架构说明"),
        "expected numbered edit plan in summary: {}",
        card.summary
    );
    assert!(!card.fingerprint.is_empty());

    // 4. Partially disabled card (Confirm enabled, Cancel still disabled) -> MUST be ignored!
    let half_disabled_html = LIVE_DISABLED_CONFIRMATION_CARD_HTML.replace(
        r#"<button disabled="" type="button" data-test-id="confirmation-primary-button-0" aria-disabled="true">"#,
        r#"<button type="button" data-test-id="confirmation-primary-button-0">"#,
    );
    assert_eq!(
        detect_confirmation_card_from_html(&half_disabled_html, &selectors),
        None,
        "card with disabled Cancel button must NOT trigger"
    );

    // 5. Chinese labels (`取消` / `确认`) inside generic card container -> MUST match!
    let chinese_card_html = r#"
    <section role="region">
      <h3>发送邮件确认</h3>
      <div data-test-id="confirmation-body">
        <p>收件人：alice@example.com</p>
        <p>主题：周报更新</p>
      </div>
      <div data-test-id="confirmation-buttons-row">
        <button type="button"><span>取消</span></button>
        <button type="button"><span>确认</span></button>
      </div>
    </section>
    "#;
    let cn_card = detect_confirmation_card_from_html(chinese_card_html, &selectors)
        .expect("Chinese confirmation card should match");
    assert_eq!(cn_card.title, "发送邮件确认");
    assert_eq!(cn_card.confirm_label, "确认");
    assert_eq!(cn_card.cancel_label, "取消");
    assert!(cn_card.summary.contains("alice@example.com"));

    // 6. Response action bar buttons only -> MUST be ignored!
    let action_bar_html = r#"
    <div data-testid="chat-response-action-bar">
      <button aria-label="Good response" type="button">thumb_up</button>
      <button aria-label="Bad response" type="button">thumb_down</button>
      <button aria-label="Copy response" type="button">content_copy</button>
    </div>
    "#;
    assert_eq!(
        detect_confirmation_card_from_html(action_bar_html, &selectors),
        None
    );

    // 7. Browser JSON payload -> Rust ConfirmationCard parser converts summaryHtml to Markdown
    let parsed = parse_confirmation_card_value(&json!({
        "title": "Send Gmail draft",
        "summaryHtml": "<p>Send email to <strong>team@example.com</strong></p>",
        "summaryText": "Send email to team@example.com",
        "confirmLabel": "Approve",
        "cancelLabel": "Decline",
        "confirmTestId": "confirmation-primary-button-0",
        "cancelTestId": "confirmation-secondary-button-0"
    }))
    .expect("parse browser card JSON");
    assert_eq!(parsed.title, "Send Gmail draft");
    assert_eq!(parsed.summary, "Send email to **team@example.com**");
    assert_eq!(parsed.confirm_label, "Approve");
    assert_eq!(parsed.cancel_label, "Decline");
}

#[test]
fn state_machine_confirmation_flush_continuation_new_turn_and_loop_guard() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2)
        .with_post_confirm_grace_polls(4);

    let card1 = ConfirmationCard::new(
        "Suggested edits to shared document",
        "Append section 6",
        "Confirm",
        "Cancel",
        Some("confirmation-primary-button-0".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    );

    // Poll 1 & 2: Preceding intro + card appear and stabilize (even while is_generating is false/settled)
    let snap_card = DomSnapshot {
        url: "https://gemini.google.com/app/chat-perm".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec![
            "<p>我准备对文档进行以下修改：</p>".to_string(),
            "<p>新增第六节 Orca 接入指南。</p>".to_string(),
        ],
        active_confirmation_card: Some(card1.clone()),
        ..Default::default()
    };

    // Poll 1 stabilizes (must NOT prematurely return Done!)
    assert_eq!(sm.step(&snap_card), StepOutcome::Continue(vec![]));

    // Poll 2 triggers ConfirmationRequired AND flushes all buffered text first!
    match sm.step(&snap_card) {
        StepOutcome::ConfirmationRequired { events, card } => {
            assert_eq!(card, card1);
            assert_eq!(
                events,
                vec![
                    CaptureEvent::MessageChunk("我准备对文档进行以下修改：".to_string()),
                    CaptureEvent::MessageChunk("\n\n新增第六节 Orca 接入指南。".to_string()),
                ]
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // User clicks Confirm -> begin post-confirmation wait
    sm.begin_post_confirmation_wait();

    // Loop guard: even if the SAME card stays in DOM for 2 polls while click registers,
    // it MUST NEVER re-prompt and MUST NOT prematurely settle as Done!
    for _ in 0..2 {
        assert_eq!(
            sm.step(&snap_card),
            StepOutcome::Continue(vec![]),
            "same card fingerprint must never re-prompt and must not settle prematurely"
        );
    }
    assert_eq!(sm.prompted_card_count(), 1);

    // Gemini begins executing post-confirm and appends a new block in the SAME turn
    let snap_post_gen = DomSnapshot {
        url: "https://gemini.google.com/app/chat-perm".to_string(),
        is_generating: true,
        completion_confirmed: Some(false),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec![
            "<p>我准备对文档进行以下修改：</p>".to_string(),
            "<p>新增第六节 Orca 接入指南。</p>".to_string(),
            "<p>已成功写入 Google Doc！</p>".to_string(),
        ],
        active_confirmation_card: None,
        ..Default::default()
    };
    assert_eq!(sm.step(&snap_post_gen), StepOutcome::Continue(vec![]));

    // Turn settles -> emits ONLY the new post-confirm block without duplicating pre-confirm text!
    let snap_settled = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        ..snap_post_gen
    };
    assert_eq!(sm.step(&snap_settled), StepOutcome::Continue(vec![]));
    match sm.step(&snap_settled) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n已成功写入 Google Doc！".to_string()
                )]
            );
            assert!(full_markdown.contains("我准备对文档进行以下修改："));
            assert!(full_markdown.contains("已成功写入 Google Doc！"));
        }
        other => panic!("expected Done after post-confirm settlement, got {:?}", other),
    }

    // Separate check: per-turn safety cap (max 5 prompts)
    let mut capped = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1)
        .with_max_confirmation_prompts(5);
    for i in 1..=6 {
        let c = ConfirmationCard::new(
            format!("Action #{}", i),
            format!("Plan #{}", i),
            "Confirm",
            "Cancel",
            None,
            None,
        );
        let s = DomSnapshot {
            is_generating: false,
            completion_confirmed: Some(true),
            response_blocks_html: vec![format!("<p>Step {}</p>", i)],
            active_confirmation_card: Some(c),
            ..Default::default()
        };
        let out = capped.step(&s);
        if i <= 5 {
            assert!(
                matches!(out, StepOutcome::ConfirmationRequired { .. }),
                "card #{} should prompt",
                i
            );
        } else {
            assert!(
                !matches!(out, StepOutcome::ConfirmationRequired { .. }),
                "card #6 must be suppressed by max 5 safety cap"
            );
        }
    }
    assert_eq!(capped.prompted_card_count(), 5);
}

#[test]
fn state_machine_handles_post_confirm_new_turn_container_seamlessly() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Final, 1)
        .with_post_confirm_grace_polls(4);

    let card = ConfirmationCard::new("Edit doc", "Update title", "Confirm", "Cancel", None, None);
    let snap1 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-a".to_string()),
        response_blocks_html: vec!["<p>准备修改标题。</p>".to_string()],
        active_confirmation_card: Some(card),
        ..Default::default()
    };
    match sm.step(&snap1) {
        StepOutcome::ConfirmationRequired { events, .. } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk("准备修改标题。".to_string())]
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    sm.begin_post_confirmation_wait();

    // Gemini opens a brand-new section[data-test-id='model-response'] with `turn-b`
    let snap2 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-b".to_string()),
        response_blocks_html: vec!["<p>标题已更新完成。</p>".to_string()],
        active_confirmation_card: None,
        ..Default::default()
    };
    match sm.step(&snap2) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n标题已更新完成。".to_string()
                )]
            );
            assert_eq!(full_markdown, "准备修改标题。\n\n标题已更新完成。");
        }
        other => panic!("expected Done on new turn, got {:?}", other),
    }
}

#[test]
fn acp_stdio_mock_permission_confirm_cancel_show_chrome_and_cancel_abort() {
    let tmp = TempDir::new().unwrap();
    let client = AsyncRpcClient::spawn(tmp.path(), 10);
    let mut client = client;
    let timeout = Duration::from_secs(5);

    // Initialize + session/new
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_response_id(1, timeout);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": "." }
    }));
    let (_, new_resp) = client.read_until_response_id(2, timeout);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    // === Case 1: CONFIRM -> continues streaming post-confirm output -> end_turn ===
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "[mock-confirm] update doc" }]
        }
    }));

    let (before_perm, perm_req) =
        client.read_until_method("session/request_permission", timeout);
    let perm_id = perm_req["id"].clone();
    assert_eq!(perm_req["params"]["sessionId"], sid);
    assert_eq!(perm_req["params"]["toolCall"]["status"], "pending");
    let tool_call_id = perm_req["params"]["toolCall"]["toolCallId"]
        .as_str()
        .unwrap()
        .to_string();
    let opts = perm_req["params"]["options"].as_array().unwrap();
    assert_eq!(opts.len(), 3);
    assert_eq!(opts[0]["optionId"], "confirm");
    assert_eq!(opts[0]["kind"], "allow_once");
    assert_eq!(opts[1]["optionId"], "cancel");
    assert_eq!(opts[1]["kind"], "reject_once");
    assert_eq!(opts[2]["optionId"], "show_chrome");
    assert_eq!(opts[2]["kind"], "reject_once");

    // Verify preceding plan text and `tool_call` arrived BEFORE permission request
    assert!(before_perm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Suggested edits")
    }));
    assert!(before_perm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call"
            && m["params"]["update"]["toolCallId"] == tool_call_id
            && m["params"]["update"]["status"] == "pending"
    }));

    // Reply with `confirm`
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": perm_id,
        "result": { "outcome": { "outcome": "selected", "optionId": "confirm" } }
    }));

    let (after_confirm, prompt_resp) = client.read_until_response_id(10, timeout);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert!(after_confirm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "in_progress"
    }));
    assert!(after_confirm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_thought_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("已确认，等待 Gemini 网页端执行")
    }));
    assert!(after_confirm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("已完成 Google Docs 更新")
    }));
    assert!(after_confirm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "completed"
    }));

    // === Case 2: CANCEL -> cleanly ends without post-confirm execution ===
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "[mock-confirm] cancel me" }]
        }
    }));
    let (_, perm_req_2) = client.read_until_method("session/request_permission", timeout);
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": perm_req_2["id"],
        "result": { "outcome": { "outcome": "selected", "optionId": "cancel" } }
    }));
    let (after_cancel, cancel_resp) = client.read_until_response_id(11, timeout);
    assert_eq!(cancel_resp["result"]["stopReason"], "end_turn");
    assert!(after_cancel.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "failed"
    }));
    assert!(!after_cancel.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("已完成 Google Docs 更新")
    }));

    // === Case 3: SHOW_CHROME -> emits handoff note and ends cleanly without cancel ===
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "[mock-confirm] handoff chrome" }]
        }
    }));
    let (_, perm_req_3) = client.read_until_method("session/request_permission", timeout);
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": perm_req_3["id"],
        "result": { "outcome": { "outcome": "selected", "optionId": "show_chrome" } }
    }));
    let (after_show, show_resp) = client.read_until_response_id(12, timeout);
    assert_eq!(show_resp["result"]["stopReason"], "end_turn");
    assert!(after_show.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "completed"
    }));
    assert!(after_show.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && m["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("已为你呼出 Chrome 窗口，请在网页端确认或取消该操作。")
    }));

    // === Case 4: session/cancel while awaiting session/request_permission (NO deadlock!) ===
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "[mock-confirm] abort mid-wait" }]
        }
    }));
    let (_, perm_req_4) = client.read_until_method("session/request_permission", timeout);
    let aborted_perm_id = perm_req_4["id"].clone();

    // Send session/cancel WITHOUT answering perm_req_4
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": sid }
    }));

    let (after_abort, abort_resp) = client.read_until_response_id(13, timeout);
    assert_eq!(abort_resp["result"]["stopReason"], "cancelled");
    assert!(
        after_abort.iter().any(|m| {
            m.get("method").and_then(|v| v.as_str()) == Some("$/cancel_request")
                && m["params"]["requestId"] == aborted_perm_id
        }),
        "expected $/cancel_request withdrawing pending permission card: {:?}",
        after_abort
    );

    // Late/stale response for aborted permission ID must be ignored without error or crash
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": aborted_perm_id,
        "result": { "outcome": { "outcome": "cancelled" } }
    }));

    // Verify server remains healthy for a follow-up normal prompt
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 14,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "prompt": [{ "type": "text", "text": "Health check after abort" }]
        }
    }));
    let (_, ok_resp) = client.read_until_response_id(14, timeout);
    assert_eq!(ok_resp["result"]["stopReason"], "end_turn");

    client.shutdown();
}

#[test]
fn selectors_config_loads_confirmation_defaults_and_legacy_overrides() {
    let embedded = SelectorsConfig::embedded_default().expect("embedded selectors");
    assert!(embedded
        .confirmation_card_containers
        .iter()
        .any(|s| s.contains("confirmation-action-card")));
    assert!(embedded
        .confirmation_confirm_buttons
        .iter()
        .any(|s| s.contains("confirmation-primary-button")));
    assert!(embedded
        .confirmation_cancel_buttons
        .iter()
        .any(|s| s.contains("confirmation-secondary-button")));
    assert!(embedded
        .confirmation_confirm_labels
        .iter()
        .any(|s| s == "Confirm"));
    assert!(embedded
        .confirmation_confirm_labels
        .iter()
        .any(|s| s == "确认"));
    assert!(embedded
        .confirmation_cancel_labels
        .iter()
        .any(|s| s == "Cancel"));
    assert!(embedded
        .confirmation_cancel_labels
        .iter()
        .any(|s| s == "取消"));

    // Legacy user override missing all confirmation_* keys still populates defaults
    let legacy: SelectorsConfig = serde_json::from_str(r#"{ "prompt_input": ["textarea"] }"#)
        .expect("parse legacy selectors.json");
    assert!(!legacy.confirmation_card_containers.is_empty());
    assert!(!legacy.confirmation_confirm_labels.is_empty());
    assert!(!legacy.confirmation_cancel_labels.is_empty());
}


#[test]
fn post_confirm_in_place_card_replacement_with_simultaneous_block_growth() {
    let mut machine = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1);

    let card = ConfirmationCard {
        fingerprint: "fp-replace-grow".to_string(),
        title: "Write file".to_string(),
        summary: "Write notes.md".to_string(),
        confirm_label: "Confirm".to_string(),
        cancel_label: "Cancel".to_string(),
        confirm_test_id: Some("confirm-btn".to_string()),
        cancel_test_id: Some("cancel-btn".to_string()),
    };

    // Poll 1: intro + confirmation card placeholder appear and trigger ConfirmationRequired
    let snap1 = DomSnapshot {
        url: "https://gemini.google.com/app/test".to_string(),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec![
            "<p>Preparing action.</p>".to_string(),
            "<p>Write file: notes.md</p>".to_string(),
        ],
        is_generating: false,
        active_confirmation_card: Some(card.clone()),
        ..Default::default()
    };
    let out1 = machine.step(&snap1);
    match out1 {
        StepOutcome::ConfirmationRequired { .. } => {}
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // User clicks Confirm
    machine.begin_post_confirmation_wait();

    // Poll 2: in the SAME poll, Gemini Web replaces block[1] in-place AND appends block[2]
    let snap2 = DomSnapshot {
        url: "https://gemini.google.com/app/test".to_string(),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec![
            "<p>Preparing action.</p>".to_string(),
            "<p>File written successfully.</p>".to_string(),
            "<p>All done!</p>".to_string(),
        ],
        is_generating: false,
        active_confirmation_card: None,
        ..Default::default()
    };
    let mut emitted_chunks: Vec<String> = Vec::new();
    let out2 = machine.step(&snap2);
    match out2 {
        StepOutcome::Continue(evs) => {
            for ev in evs {
                if let CaptureEvent::MessageChunk(c) = ev {
                    emitted_chunks.push(c);
                }
            }
        }
        StepOutcome::Done { events, .. } => {
            for ev in events {
                if let CaptureEvent::MessageChunk(c) = ev {
                    emitted_chunks.push(c);
                }
            }
        }
        other => panic!("unexpected outcome on snap2: {:?}", other),
    }

    // Poll 3: stable settle -> Done
    let out3 = machine.step(&snap2);
    let final_md = match out3 {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            for ev in events {
                if let CaptureEvent::MessageChunk(c) = ev {
                    emitted_chunks.push(c);
                }
            }
            full_markdown
        }
        other => panic!("expected Done on snap3, got {:?}", other),
    };

    let joined_emitted = emitted_chunks.concat();
    assert!(
        joined_emitted.contains("File written successfully."),
        "in-place replaced block[1] must be emitted even when block count grew simultaneously; got: {:?}",
        joined_emitted
    );
    assert!(
        joined_emitted.contains("All done!"),
        "newly appended block[2] must also be emitted; got: {:?}",
        joined_emitted
    );
    assert!(final_md.contains("File written successfully."));
    assert!(final_md.contains("All done!"));
}

#[test]
fn prepend_extra_markdown_notes_preserves_forward_order_and_dedups() {
    use gemini_web_acp::gemini_web::prepend_extra_markdown_notes;

    let notes = vec![
        "**Card 1**
First confirmation".to_string(),
        "**Card 2**
Second confirmation".to_string(),
    ];

    let combined = prepend_extra_markdown_notes(&notes, "Final response".to_string());
    assert_eq!(
        combined,
        "**Card 1**
First confirmation

**Card 2**
Second confirmation

Final response"
    );

    let empty_body = prepend_extra_markdown_notes(&notes, String::new());
    assert_eq!(
        empty_body,
        "**Card 1**
First confirmation

**Card 2**
Second confirmation"
    );

    let partial_dup = prepend_extra_markdown_notes(
        &notes,
        "**Card 1**
First confirmation

Final response".to_string(),
    );
    assert_eq!(
        partial_dup,
        "**Card 2**
Second confirmation

**Card 1**
First confirmation

Final response"
    );
}

#[test]
fn confirmation_card_excluded_from_phase2_markdown_while_active_detection_remains_intact() {
    use gemini_web_acp::state_machine::strip_confirmation_card_html;

    let selectors = SelectorsConfig::embedded_default().expect("embedded selectors");
    let active_card_html = LIVE_DISABLED_CONFIRMATION_CARD_HTML
        .replace(r#"disabled="" "#, "")
        .replace(r#" aria-disabled="true""#, "");
    let full_turn_html = format!(
        "<div data-model-response-turn-id=\"turn-doc-1\"><p>我已准备好更新共享文档。</p>{}</div>",
        active_card_html
    );

    // 1. Live confirmation card detection on full turn HTML MUST still succeed 100% identically
    let detected = detect_confirmation_card_from_html(&full_turn_html, &selectors)
        .expect("active confirmation card must still be detected on full turn DOM");
    assert_eq!(
        detected.title,
        "Suggested edits to shared document (changes attributed to you)"
    );
    assert_eq!(detected.confirm_label, "Confirm");
    assert_eq!(detected.cancel_label, "Cancel");

    // 2. Pure-Rust Phase 2 HTML sanitizer strips the confirmation card while keeping real prose
    let stripped = strip_confirmation_card_html(&full_turn_html);
    assert!(stripped.contains("我已准备好更新共享文档。"));
    assert!(!stripped.contains("confirmation-action-card"));
    assert!(!stripped.contains("Suggested edits to shared document"));
    assert!(!stripped.contains("confirmation-buttons-row"));

    // 3. ResponseCaptureMachine excludes confirmation card blocks from Phase 2 Markdown
    //    (both block mode and legacy response_html mode) while still triggering ConfirmationRequired
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1);
    let snap = DomSnapshot {
        url: "https://gemini.google.com/app/doc-card-leak".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-doc-1".to_string()),
        response_blocks_html: vec![
            "<p>我已准备好更新共享文档。</p>".to_string(),
            active_card_html.clone(),
        ],
        active_confirmation_card: Some(detected.clone()),
        ..Default::default()
    };
    match sm.step(&snap) {
        StepOutcome::ConfirmationRequired { events, card } => {
            assert_eq!(card, detected);
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "我已准备好更新共享文档。".to_string()
                )]
            );
            assert!(
                !sm.full_markdown().contains("Suggested edits to shared document"),
                "confirmation card title/body must NEVER leak into full_markdown: {}",
                sm.full_markdown()
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // 4. Card-only turn (no preceding prose): emits ZERO MessageChunks before ConfirmationRequired
    let mut card_only_sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1);
    let card_only_snap = DomSnapshot {
        url: "https://gemini.google.com/app/doc-card-only".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-doc-2".to_string()),
        response_html: active_card_html,
        active_confirmation_card: Some(detected.clone()),
        ..Default::default()
    };
    match card_only_sm.step(&card_only_snap) {
        StepOutcome::ConfirmationRequired { events, card } => {
            assert_eq!(card, detected);
            assert!(
                events.is_empty(),
                "card-only turn must NOT emit card body as MessageChunk: {:?}",
                events
            );
            assert!(card_only_sm.full_markdown().is_empty());
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }
}

#[test]
fn post_confirm_thinking_resumes_then_suppresses_late_thoughts_after_post_confirm_answer_starts() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1)
        .with_post_confirm_grace_polls(4);

    let card = ConfirmationCard::new(
        "Google Docs",
        "Let Gemini share info to complete your task?",
        "Confirm",
        "Cancel",
        Some("confirmation-primary-button-0".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    );

    // Phase 1 (pre-confirm): thinking streams normally
    let p1 = DomSnapshot {
        url: "https://gemini.google.com/app/post-confirm-thoughts".to_string(),
        is_generating: true,
        completion_confirmed: Some(false),
        turn_id: Some("turn-1".to_string()),
        thought_heading: Some("Preparing Google Docs query".to_string()),
        thought_items: vec!["Inspecting user request".to_string()],
        ..Default::default()
    };
    assert_eq!(
        sm.step(&p1),
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Preparing Google Docs query\n".to_string()),
            CaptureEvent::ThoughtChunk("Inspecting user request\n".to_string()),
        ])
    );

    // Phase 2 (pre-confirm): answer starts streaming (Block 0 emits -> answer_streaming_started = true)
    let p2 = DomSnapshot {
        response_blocks_html: vec![
            "<p>我需要先查询你的 Google Docs。</p>".to_string(),
            "<p>请在下方确认权限。</p>".to_string(),
        ],
        ..p1.clone()
    };
    assert_eq!(
        sm.step(&p2),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "我需要先查询你的 Google Docs。".to_string()
        )])
    );

    // Late pre-confirm thought arrives after Block 0 emitted -> MUST be suppressed
    let p3 = DomSnapshot {
        thought_items: vec![
            "Inspecting user request".to_string(),
            "Late pre-confirm note".to_string(),
        ],
        ..p2.clone()
    };
    assert_eq!(
        sm.step(&p3),
        StepOutcome::Continue(vec![]),
        "late pre-confirm thought after MessageChunk must be suppressed"
    );

    // Confirmation card appears -> flushes Block 1 and requests permission
    let p4 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        active_confirmation_card: Some(card.clone()),
        ..p3.clone()
    };
    match sm.step(&p4) {
        StepOutcome::ConfirmationRequired { events, card: c } => {
            assert_eq!(c, card);
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n请在下方确认权限。".to_string()
                )]
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // User approves confirmation -> begin_post_confirmation_wait resets answer_streaming_started!
    sm.begin_post_confirmation_wait();

    // Post-confirm thinking cycle runs BEFORE post-confirm answer blocks emit:
    // new post-confirm thinking steps MUST stream normally, while old absorbed pre-confirm steps do NOT re-emit!
    let p5 = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        thought_heading: Some("Searching Google Docs".to_string()),
        thought_items: vec![
            "Inspecting user request".to_string(),
            "Late pre-confirm note".to_string(),
            "[Tool] Google Docs".to_string(),
            "Reading matched SOP document".to_string(),
        ],
        active_confirmation_card: None,
        ..p4.clone()
    };
    assert_eq!(
        sm.step(&p5),
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Searching Google Docs\n".to_string()),
            CaptureEvent::ThoughtChunk("[Tool] Google Docs\n".to_string()),
            CaptureEvent::ThoughtChunk("Reading matched SOP document\n".to_string()),
        ]),
        "post-confirm thinking steps must stream normally before post-confirm answer begins"
    );

    // Post-confirm answer starts streaming (Block 2 seals & emits -> answer_streaming_started = true again)
    let p6 = DomSnapshot {
        response_blocks_html: vec![
            "<p>我需要先查询你的 Google Docs。</p>".to_string(),
            "<p>请在下方确认权限。</p>".to_string(),
            "<p>已读取到 SOP 文档的核心内容。</p>".to_string(),
            "<p>整理结果如下...</p>".to_string(),
        ],
        ..p5.clone()
    };
    assert_eq!(
        sm.step(&p6),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "\n\n已读取到 SOP 文档的核心内容。".to_string()
        )])
    );

    // Late post-confirm thought & "✓ Complete" arrive AFTER post-confirm answer started -> MUST be suppressed!
    let p7 = DomSnapshot {
        thought_heading: Some("Finished reading SOP document".to_string()),
        thought_items: vec![
            "Inspecting user request".to_string(),
            "Late pre-confirm note".to_string(),
            "[Tool] Google Docs".to_string(),
            "Reading matched SOP document".to_string(),
            "Late post-confirm trailing step".to_string(),
            "✓ Complete".to_string(),
        ],
        thought_complete: true,
        response_blocks_html: vec![
            "<p>我需要先查询你的 Google Docs。</p>".to_string(),
            "<p>请在下方确认权限。</p>".to_string(),
            "<p>已读取到 SOP 文档的核心内容。</p>".to_string(),
            "<p>整理结果如下：共 6 个章节。</p>".to_string(),
        ],
        ..p6.clone()
    };
    assert_eq!(
        sm.step(&p7),
        StepOutcome::Continue(vec![]),
        "late post-confirm thoughts/Complete must be suppressed once post-confirm answer starts"
    );

    // Settle -> Done cleanly flushes final block without splitting
    let p8 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        ..p7.clone()
    };
    match sm.step(&p8) {
        StepOutcome::Done {
            events,
            full_markdown,
            thoughts,
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n整理结果如下：共 6 个章节。".to_string()
                )]
            );
            assert!(full_markdown.contains("已读取到 SOP 文档的核心内容。"));
            assert!(full_markdown.contains("整理结果如下：共 6 个章节。"));
            assert!(thoughts.iter().any(|t| t == "[Tool] Google Docs"));
            assert!(thoughts.iter().any(|t| t == "Reading matched SOP document"));
            assert!(!thoughts.iter().any(|t| t.contains("Late post-confirm")));
            assert!(!thoughts.iter().any(|t| t.contains("Late pre-confirm")));
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn confirmation_card_excluded_from_phase2_markdown_while_still_detected() {
    let selectors = SelectorsConfig::embedded_default().expect("embedded selectors");

    // Active version of the real captured Google Docs confirmation card
    let active_card_html = LIVE_DISABLED_CONFIRMATION_CARD_HTML
        .replace(r#"disabled="" "#, "")
        .replace(r#" aria-disabled="true""#, "");

    let turn_html = format!(
        r#"<div data-model-response-turn-id="turn-doc-1"><p>已为你准备好文档修改计划，请在确认卡片中授权。</p>{}</div>"#,
        active_card_html
    );

    // 1. Live DOM detector MUST still detect activeConfirmationCard cleanly
    let card = detect_confirmation_card_from_html(&turn_html, &selectors)
        .expect("active confirmation card must still be detected on full turn HTML");
    assert_eq!(
        card.title,
        "Suggested edits to shared document (changes attributed to you)"
    );
    assert_eq!(card.confirm_label, "Confirm");
    assert_eq!(card.cancel_label, "Cancel");

    // 2. Stripping confirmation card HTML preserves surrounding prose and removes the entire card
    let stripped = strip_confirmation_card_html(&turn_html);
    assert!(stripped.contains("已为你准备好文档修改计划"));
    assert!(!stripped.contains("confirmation-action-card"));
    assert!(!stripped.contains("Suggested edits to shared document"));
    assert!(!stripped.contains("补充核心架构说明"));
    assert!(!stripped.contains("Confirm"));

    // 3. ResponseCaptureMachine excludes confirmation card blocks from Phase 2 Markdown
    //    even if a confirmation card HTML block is present in response_blocks_html
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1);
    let snap_only_card = DomSnapshot {
        url: "https://gemini.google.com/app/doc-card-only".to_string(),
        turn_id: Some("turn-doc-only".to_string()),
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![active_card_html.clone()],
        active_confirmation_card: Some(card.clone()),
        ..Default::default()
    };
    match sm.step(&snap_only_card) {
        StepOutcome::ConfirmationRequired { events, card: detected } => {
            assert_eq!(detected, card);
            assert!(
                events.is_empty(),
                "confirmation-card-only turn must NOT emit any MessageChunk, got: {:?}",
                events
            );
            assert!(
                sm.full_markdown().is_empty(),
                "confirmation card body must NOT leak into full_markdown: {:?}",
                sm.full_markdown()
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // 4. Legacy response_html mode also excludes confirmation card while keeping real prose
    let mut sm_legacy = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 1);
    let snap_mixed = DomSnapshot {
        url: "https://gemini.google.com/app/doc-card-mixed".to_string(),
        turn_id: Some("turn-doc-mixed".to_string()),
        is_generating: false,
        completion_confirmed: Some(true),
        response_html: turn_html,
        active_confirmation_card: Some(card.clone()),
        ..Default::default()
    };
    match sm_legacy.step(&snap_mixed) {
        StepOutcome::ConfirmationRequired { events, .. } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "已为你准备好文档修改计划，请在确认卡片中授权。".to_string()
                )]
            );
            let md = sm_legacy.full_markdown();
            assert!(md.contains("已为你准备好文档修改计划"));
            assert!(!md.contains("Suggested edits to shared document"));
            assert!(!md.contains("补充核心架构说明"));
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }
}

#[test]
fn post_confirm_continuation_re_enables_thoughts_then_suppresses_after_post_answer_starts() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2)
        .with_post_confirm_grace_polls(4);

    let card = ConfirmationCard::new(
        "Google Docs",
        "Let Gemini share info to complete your task?",
        "Confirm",
        "Cancel",
        Some("confirmation-primary-button-0".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    );

    // Poll 1: Pre-confirm thinking step streams normally
    let pre_thought = DomSnapshot {
        url: "https://gemini.google.com/app/post-confirm-thoughts".to_string(),
        turn_id: Some("turn-1".to_string()),
        is_generating: true,
        completion_confirmed: Some(false),
        thought_heading: Some("Planning Google Docs lookup".to_string()),
        thought_items: vec!["Preparing Google Docs query".to_string()],
        ..Default::default()
    };
    assert_eq!(
        sm.step(&pre_thought),
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Planning Google Docs lookup\n".to_string()),
            CaptureEvent::ThoughtChunk("Preparing Google Docs query\n".to_string()),
        ])
    );

    // Poll 2 & 3: Preceding intro + active confirmation card -> flushes intro & requests permission
    let pre_card = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        thought_complete: true,
        response_blocks_html: vec!["<p>准备查询你的 Google Docs。</p>".to_string()],
        active_confirmation_card: Some(card.clone()),
        ..pre_thought.clone()
    };
    assert_eq!(
        sm.step(&pre_card),
        StepOutcome::Continue(vec![CaptureEvent::ThoughtChunk("Complete\n".to_string())])
    );
    match sm.step(&pre_card) {
        StepOutcome::ConfirmationRequired { events, card: c } => {
            assert_eq!(c, card);
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "准备查询你的 Google Docs。".to_string()
                )]
            );
        }
        other => panic!("expected ConfirmationRequired, got {:?}", other),
    }

    // User clicks Confirm -> begin_post_confirmation_wait MUST reset answer_streaming_started
    // so post-confirm thinking steps stream normally before the post-confirm answer starts!
    sm.begin_post_confirmation_wait();

    // Poll 4: Post-confirm thinking cycle starts (thought_complete clears back to false)
    let post_think_1 = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        thought_heading: Some("Executing Google Docs query".to_string()),
        thought_items: vec![
            "Preparing Google Docs query".to_string(),
            "[Tool] Google Docs".to_string(),
            "Reading matched document sections".to_string(),
        ],
        thought_complete: false,
        response_blocks_html: vec!["<p>准备查询你的 Google Docs。</p>".to_string()],
        active_confirmation_card: None,
        ..pre_card.clone()
    };
    assert_eq!(
        sm.step(&post_think_1),
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Executing Google Docs query\n".to_string()),
            CaptureEvent::ThoughtChunk("[Tool] Google Docs\n".to_string()),
            CaptureEvent::ThoughtChunk("Reading matched document sections\n".to_string()),
        ]),
        "post-confirm thinking steps must stream normally before post-confirm answer begins"
    );

    // Poll 5: Post-confirm answer starts streaming (block 1 seals -> MessageChunk emitted)
    let post_answer_1 = DomSnapshot {
        response_blocks_html: vec![
            "<p>准备查询你的 Google Docs。</p>".to_string(),
            "<p>已读取文档内容，摘要如下：</p>".to_string(),
            "<p>详细要点正在生成...".to_string(),
        ],
        ..post_think_1.clone()
    };
    assert_eq!(
        sm.step(&post_answer_1),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "\n\n已读取文档内容，摘要如下：".to_string()
        )])
    );

    // Poll 6: Late post-confirm thinking step + Complete arrives AFTER post-confirm answer started
    // -> MUST be suppressed so the post-confirm reply is NOT split!
    let post_late_thought = DomSnapshot {
        thought_heading: Some("Finished reading Google Docs.".to_string()),
        thought_items: vec![
            "Preparing Google Docs query".to_string(),
            "[Tool] Google Docs".to_string(),
            "Reading matched document sections".to_string(),
            "Late post-confirm trailing step".to_string(),
            "✓ Complete".to_string(),
        ],
        thought_complete: true,
        response_blocks_html: vec![
            "<p>准备查询你的 Google Docs。</p>".to_string(),
            "<p>已读取文档内容，摘要如下：</p>".to_string(),
            "<p>1. 架构说明已同步完成。</p>".to_string(),
        ],
        ..post_answer_1.clone()
    };
    assert_eq!(
        sm.step(&post_late_thought),
        StepOutcome::Continue(vec![]),
        "late post-confirm ThoughtChunks must be suppressed once post-confirm answer has started"
    );

    // Poll 7 & 8: Turn settles -> emits final block cleanly with ZERO mid-reply ThoughtChunks
    let post_settled = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        ..post_late_thought
    };
    assert_eq!(sm.step(&post_settled), StepOutcome::Continue(vec![]));
    match sm.step(&post_settled) {
        StepOutcome::Done {
            events,
            full_markdown,
            thoughts,
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n1. 架构说明已同步完成。".to_string()
                )]
            );
            assert!(full_markdown.contains("已读取文档内容，摘要如下："));
            assert!(full_markdown.contains("1. 架构说明已同步完成。"));
            assert!(thoughts.iter().any(|t| t == "[Tool] Google Docs"));
            assert!(
                !thoughts.iter().any(|t| t.contains("Late post-confirm")),
                "late post-confirm thought must not be recorded: {:?}",
                thoughts
            );
        }
        other => panic!("expected Done, got {:?}", other),
    }
}
