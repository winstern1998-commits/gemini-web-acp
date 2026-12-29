use gemini_web_acp::gemini_web::{
    is_prompt_submitted, parse_submit_probe_value, send_button_wait_timeout, should_retry_submit,
    upload_wait_timeout, SubmitExpectation, SubmitProbeState, TurnBaseline,
};
use serde_json::json;
use std::time::Duration;

#[test]
fn normal_submission_verified_by_composer_and_attachments_cleared() {
    let baseline = TurnBaseline {
        turn_count: 1,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: false,
        is_generating: false,
    };
    let expected = SubmitExpectation {
        has_text: true,
        has_images: true,
    };

    // Both text and attachments cleared -> submitted, do not retry
    let probe = SubmitProbeState {
        turn_count: 1,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: false,
        attachment_preview_count: 0,
        send_enabled: false,
    };
    assert!(is_prompt_submitted(&baseline, &probe, expected));
    assert!(!should_retry_submit(&baseline, &probe, expected));

    // Text-only prompt cleared -> submitted, do not retry
    let text_only = SubmitExpectation {
        has_text: true,
        has_images: false,
    };
    assert!(is_prompt_submitted(&baseline, &probe, text_only));
    assert!(!should_retry_submit(&baseline, &probe, text_only));
}

#[test]
fn submission_verified_by_new_user_turn_or_stop_button_even_if_composer_read_lags() {
    let baseline = TurnBaseline {
        turn_count: 2,
        user_turn_count: 2,
        response_count: 2,
        last_turn_id: Some("turn-2".to_string()),
        stop_visible: false,
        is_generating: false,
    };
    let expected = SubmitExpectation {
        has_text: true,
        has_images: true,
    };

    // New user turn appeared while composer DOM read still lags
    let probe_user_turn = SubmitProbeState {
        turn_count: 2,
        user_turn_count: 3,
        response_count: 2,
        last_turn_id: Some("turn-2".to_string()),
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: true,
        attachment_preview_count: 3,
        send_enabled: true,
    };
    assert!(is_prompt_submitted(&baseline, &probe_user_turn, expected));
    assert!(!should_retry_submit(&baseline, &probe_user_turn, expected));

    // stop_button became visible while composer read still lags
    let probe_stop = SubmitProbeState {
        turn_count: 2,
        user_turn_count: 2,
        response_count: 2,
        last_turn_id: Some("turn-2".to_string()),
        stop_visible: true,
        is_generating: true,
        composer_text_non_empty: true,
        attachment_preview_count: 3,
        send_enabled: false,
    };
    assert!(is_prompt_submitted(&baseline, &probe_stop, expected));
    assert!(!should_retry_submit(&baseline, &probe_stop, expected));

    // Response count or last_turn_id changed -> also submitted & never retry
    let probe_response = SubmitProbeState {
        turn_count: 2,
        user_turn_count: 2,
        response_count: 3,
        last_turn_id: Some("turn-2".to_string()),
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: true,
        attachment_preview_count: 1,
        send_enabled: true,
    };
    assert!(is_prompt_submitted(&baseline, &probe_response, expected));
    assert!(!should_retry_submit(&baseline, &probe_response, expected));

    let probe_turn_id = SubmitProbeState {
        turn_count: 2,
        user_turn_count: 2,
        response_count: 2,
        last_turn_id: Some("turn-3".to_string()),
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: true,
        attachment_preview_count: 1,
        send_enabled: true,
    };
    assert!(is_prompt_submitted(&baseline, &probe_turn_id, expected));
    assert!(!should_retry_submit(&baseline, &probe_turn_id, expected));
}

#[test]
fn swallowed_click_leaves_prompt_in_composer_and_allows_retry() {
    let baseline = TurnBaseline {
        turn_count: 0,
        user_turn_count: 0,
        response_count: 0,
        last_turn_id: None,
        stop_visible: false,
        is_generating: false,
    };
    let expected = SubmitExpectation {
        has_text: true,
        has_images: true,
    };

    // Live bug scenario: 3 images + text still sitting in composer with Send button enabled
    let probe = SubmitProbeState {
        turn_count: 0,
        user_turn_count: 0,
        response_count: 0,
        last_turn_id: None,
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: true,
        attachment_preview_count: 3,
        send_enabled: true,
    };
    assert!(!is_prompt_submitted(&baseline, &probe, expected));
    assert!(should_retry_submit(&baseline, &probe, expected));

    // Partial state: text cleared or not yet, but 3 image attachments are still sitting in composer
    let probe_attachments_stuck = SubmitProbeState {
        composer_text_non_empty: false,
        attachment_preview_count: 3,
        ..probe.clone()
    };
    assert!(!is_prompt_submitted(
        &baseline,
        &probe_attachments_stuck,
        expected
    ));
    assert!(should_retry_submit(
        &baseline,
        &probe_attachments_stuck,
        expected
    ));
}

#[test]
fn double_submit_protection_blocks_retry_when_turn_or_generation_active() {
    let baseline = TurnBaseline {
        turn_count: 1,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: false,
        is_generating: false,
    };
    let expected = SubmitExpectation {
        has_text: true,
        has_images: false,
    };

    // New turn container appeared even though composer_text_non_empty is ambiguously true
    let probe_new_turn = SubmitProbeState {
        turn_count: 2,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: false,
        is_generating: false,
        composer_text_non_empty: true,
        attachment_preview_count: 0,
        send_enabled: true,
    };
    assert!(is_prompt_submitted(&baseline, &probe_new_turn, expected));
    assert!(!should_retry_submit(&baseline, &probe_new_turn, expected));

    // Generating indicator active even without stop_button -> do not retry
    let probe_generating = SubmitProbeState {
        turn_count: 1,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: false,
        is_generating: true,
        composer_text_non_empty: true,
        attachment_preview_count: 0,
        send_enabled: false,
    };
    assert!(is_prompt_submitted(&baseline, &probe_generating, expected));
    assert!(!should_retry_submit(&baseline, &probe_generating, expected));

    // Edge case: baseline already had stop_visible=true and probe still has stop_visible=true.
    // Not treated as newly submitted by stop_visible alone, yet double-submit guard STILL blocks retry.
    let busy_baseline = TurnBaseline {
        stop_visible: true,
        is_generating: true,
        ..baseline
    };
    let probe_still_busy = SubmitProbeState {
        turn_count: 1,
        user_turn_count: 1,
        response_count: 1,
        last_turn_id: Some("turn-1".to_string()),
        stop_visible: true,
        is_generating: true,
        composer_text_non_empty: true,
        attachment_preview_count: 0,
        send_enabled: false,
    };
    assert!(!is_prompt_submitted(
        &busy_baseline,
        &probe_still_busy,
        expected
    ));
    assert!(!should_retry_submit(
        &busy_baseline,
        &probe_still_busy,
        expected
    ));
}

#[test]
fn image_only_prompt_submission_verification() {
    let baseline = TurnBaseline::default();
    let expected = SubmitExpectation {
        has_text: false,
        has_images: true,
    };

    // Attachments still present -> not submitted, retry allowed
    let still_attached = SubmitProbeState {
        composer_text_non_empty: false,
        attachment_preview_count: 2,
        send_enabled: true,
        ..Default::default()
    };
    assert!(!is_prompt_submitted(&baseline, &still_attached, expected));
    assert!(should_retry_submit(&baseline, &still_attached, expected));

    // Attachments cleared -> submitted, do not retry
    let cleared = SubmitProbeState {
        composer_text_non_empty: false,
        attachment_preview_count: 0,
        send_enabled: false,
        ..Default::default()
    };
    assert!(is_prompt_submitted(&baseline, &cleared, expected));
    assert!(!should_retry_submit(&baseline, &cleared, expected));
}

#[test]
fn scaled_upload_wait_timeout_and_send_wait_timeout() {
    assert_eq!(upload_wait_timeout(0), Duration::from_secs(15));
    assert_eq!(upload_wait_timeout(1), Duration::from_secs(15));
    assert_eq!(upload_wait_timeout(2), Duration::from_secs(20));
    assert_eq!(upload_wait_timeout(3), Duration::from_secs(25));
    assert_eq!(upload_wait_timeout(4), Duration::from_secs(30));
    assert_eq!(upload_wait_timeout(5), Duration::from_secs(35));
    assert_eq!(upload_wait_timeout(8), Duration::from_secs(35));
    assert_eq!(upload_wait_timeout(100), Duration::from_secs(35));

    assert_eq!(send_button_wait_timeout(false), Duration::from_secs(5));
    assert_eq!(send_button_wait_timeout(true), Duration::from_secs(20));
}

#[test]
fn parses_submit_probe_json_payload() {
    let val = json!({
        "turnCount": 2,
        "userTurnCount": 3,
        "responseCount": 2,
        "lastTurnId": "r_abc123",
        "stopVisible": true,
        "isGenerating": true,
        "composerTextNonEmpty": false,
        "attachmentPreviewCount": 0,
        "sendEnabled": false
    });
    let parsed = parse_submit_probe_value(&val);
    assert_eq!(parsed.turn_count, 2);
    assert_eq!(parsed.user_turn_count, 3);
    assert_eq!(parsed.response_count, 2);
    assert_eq!(parsed.last_turn_id.as_deref(), Some("r_abc123"));
    assert!(parsed.stop_visible);
    assert!(parsed.is_generating);
    assert!(!parsed.composer_text_non_empty);
    assert_eq!(parsed.attachment_preview_count, 0);
    assert!(!parsed.send_enabled);
}
