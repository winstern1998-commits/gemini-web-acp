use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::{
    build_capture_dom_snapshot_expr, build_probe_submit_state_expr, build_read_turn_baseline_expr,
    is_prompt_submitted, parse_snapshot_value, parse_submit_probe_value, parse_turn_baseline_value,
    should_retry_submit, SubmitExpectation, SubmitProbeState, TurnBaseline,
};
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome, DEFAULT_STABLE_POLLS,
    DEFAULT_TURN_ERROR_CONFIRM_POLLS,
};
use serde_json::json;

#[test]
fn selectors_streaming_indicators_exclude_all_terminal_statuses() {
    let embedded = SelectorsConfig::embedded_default().expect("embedded selectors");
    let defaulted: SelectorsConfig = serde_json::from_str("{}").expect("defaulted selectors");

    for cfg in [&embedded, &defaulted] {
        let model_resp_selectors: Vec<&String> = cfg
            .streaming_indicators
            .iter()
            .filter(|s| s.contains("model-response"))
            .collect();
        assert!(
            model_resp_selectors.len() >= 2,
            "expected both data-test-id and data-testid model-response selectors, got {:?}",
            model_resp_selectors
        );
        for sel in model_resp_selectors {
            for terminal in ["settled", "failed", "error", "cancelled", "aborted"] {
                let needle = format!(":not([data-turn-status='{}'])", terminal);
                assert!(
                    sel.contains(&needle),
                    "streaming indicator selector {:?} must exclude {}",
                    sel,
                    needle
                );
            }
        }
    }
}

#[test]
fn js_expressions_harden_against_historical_failed_turns_even_with_stale_selectors() {
    // Simulate a user who has a stale custom selectors.json on disk using the legacy
    // :not([data-turn-status='settled']) selector.
    let mut stale = SelectorsConfig::embedded_default().expect("embedded selectors");
    stale.streaming_indicators = vec![
        "section[data-test-id='model-response']:not([data-turn-status='settled'])".to_string(),
    ];

    let baseline = TurnBaseline {
        turn_count: 17,
        user_turn_count: 17,
        response_count: 16,
        last_turn_id: Some("ve-uid-17".to_string()),
        stop_visible: false,
        is_generating: false,
    };

    let baseline_js = build_read_turn_baseline_expr(&stale).expect("baseline expr");
    let probe_js = build_probe_submit_state_expr(&stale).expect("probe expr");
    let snap_js = build_capture_dom_snapshot_expr(&stale, &baseline).expect("snapshot expr");

    for (name, js) in [
        ("baseline", &baseline_js),
        ("probe", &probe_js),
        ("snapshot", &snap_js),
    ] {
        assert!(
            js.contains("TERMINAL_TURN_STATUSES")
                && js.contains("'failed'")
                && js.contains("'error'")
                && js.contains("'cancelled'")
                && js.contains("'aborted'"),
            "{} JS must exclude all terminal turn statuses",
            name
        );
        assert!(
            js.contains("response-failure-inline-card"),
            "{} JS must check response-failure-inline-card",
            name
        );
        assert!(
            js.contains("findActiveStreamingIndicator"),
            "{} JS must use turn-scoped findActiveStreamingIndicator",
            name
        );
        assert!(
            js.contains("extractTurnId"),
            "{} JS must use extractTurnId for empty-string turn-id fallback",
            name
        );
    }

    assert!(
        baseline_js.contains("isGenerating"),
        "baseline JS must report isGenerating for submit symmetry"
    );
    assert!(
        snap_js.contains("response-failure-inline-message") && snap_js.contains("turnError"),
        "snapshot JS must extract turnError from response-failure-inline-message"
    );
}

#[test]
fn turn_error_fails_fast_after_consecutive_non_generating_polls() {
    assert_eq!(DEFAULT_TURN_ERROR_CONFIRM_POLLS, 2);
    let mut sm = ResponseCaptureMachine::new(DeliveryMode::Stream);

    let failed_snap = DomSnapshot {
        url: "https://gemini.google.com/app/failed-turn-test".to_string(),
        is_generating: false,
        completion_confirmed: Some(false),
        turn_id: Some("ve-uid-17".to_string()),
        turn_error: Some("Can't reach Gemini.".to_string()),
        ..Default::default()
    };

    // Poll 1: guarded against single-poll transient DOM glitch
    assert_eq!(sm.step(&failed_snap), StepOutcome::Continue(vec![]));
    // Poll 2: fails fast instead of hanging for 600s
    assert_eq!(
        sm.step(&failed_snap),
        StepOutcome::Failed("Can't reach Gemini.".to_string())
    );
}

#[test]
fn transient_turn_error_or_active_generation_does_not_false_trigger_failure() {
    let mut sm = ResponseCaptureMachine::new(DeliveryMode::Stream);

    // If stop button is still active (is_generating == true), never fail fast yet
    let gen_err = DomSnapshot {
        url: "https://gemini.google.com/app/transient-err".to_string(),
        is_generating: true,
        turn_id: Some("turn-1".to_string()),
        turn_error: Some("Can't reach Gemini.".to_string()),
        ..Default::default()
    };
    assert_eq!(sm.step(&gen_err), StepOutcome::Continue(vec![]));
    assert_eq!(sm.step(&gen_err), StepOutcome::Continue(vec![]));
    assert_eq!(sm.step(&gen_err), StepOutcome::Continue(vec![]));

    // Single non-generating error poll followed by a clean recovery poll resets the counter
    let one_err = DomSnapshot {
        is_generating: false,
        ..gen_err.clone()
    };
    assert_eq!(sm.step(&one_err), StepOutcome::Continue(vec![]));

    let recovered = DomSnapshot {
        url: "https://gemini.google.com/app/transient-err".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec!["<p>Recovered reply.</p>".to_string()],
        turn_error: None,
        ..Default::default()
    };
    for _ in 1..DEFAULT_STABLE_POLLS {
        assert_eq!(sm.step(&recovered), StepOutcome::Continue(vec![]));
    }
    match sm.step(&recovered) {
        StepOutcome::Done { full_markdown, .. } => {
            assert_eq!(full_markdown, "Recovered reply.");
        }
        other => panic!("expected Done after transient error cleared, got {:?}", other),
    }
}

#[test]
fn is_prompt_submitted_and_should_retry_symmetry_with_preexisting_is_generating() {
    let expected = SubmitExpectation {
        has_text: true,
        has_images: false,
    };

    // Stale indicator present before submit (baseline.is_generating == true, stop_visible == false).
    // Click is swallowed: text remains in composer, no turn progressed, stop_visible == false.
    let stale_baseline = TurnBaseline {
        turn_count: 17,
        user_turn_count: 17,
        response_count: 16,
        last_turn_id: Some("ve-uid-17".to_string()),
        stop_visible: false,
        is_generating: true,
    };
    let stuck_probe = SubmitProbeState {
        turn_count: 17,
        user_turn_count: 17,
        response_count: 16,
        last_turn_id: Some("ve-uid-17".to_string()),
        stop_visible: false,
        is_generating: true,
        composer_text_non_empty: true,
        attachment_preview_count: 0,
        send_enabled: true,
    };

    // Must NOT falsely report submitted, and MUST allow retry instead of short-circuiting to Ok(())!
    assert!(!is_prompt_submitted(&stale_baseline, &stuck_probe, expected));
    assert!(should_retry_submit(&stale_baseline, &stuck_probe, expected));

    // When stop_visible transitions false -> true, submission IS confirmed and retry is blocked
    let started_probe = SubmitProbeState {
        stop_visible: true,
        ..stuck_probe.clone()
    };
    assert!(is_prompt_submitted(&stale_baseline, &started_probe, expected));
    assert!(!should_retry_submit(&stale_baseline, &started_probe, expected));

    // Clean baseline (is_generating == false): probe.is_generating == true confirms submission
    let clean_baseline = TurnBaseline {
        is_generating: false,
        ..stale_baseline
    };
    assert!(is_prompt_submitted(&clean_baseline, &stuck_probe, expected));
    assert!(!should_retry_submit(&clean_baseline, &stuck_probe, expected));
}

#[test]
fn single_block_no_reply_and_multi_block_reply_after_failed_turn_settle_cleanly() {
    // Case A: Single-block NO_REPLY turn settles cleanly when is_generating == false
    let mut sm_single = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let no_reply_snap = DomSnapshot {
        url: "https://gemini.google.com/app/after-failed-single".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-18".to_string()),
        response_blocks_html: vec!["<p>NO_REPLY</p>".to_string()],
        ..Default::default()
    };
    for _ in 1..DEFAULT_STABLE_POLLS {
        assert_eq!(sm_single.step(&no_reply_snap), StepOutcome::Continue(vec![]));
    }
    match sm_single.step(&no_reply_snap) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk("NO_REPLY".to_string())]
            );
            assert_eq!(full_markdown, "NO_REPLY");
        }
        other => panic!("expected Done for single-block NO_REPLY, got {:?}", other),
    }

    // Case B: Multi-block reply streams sealed blocks while generating, then flushes final tail
    // block cleanly once is_generating transitions to false (no tail truncation!).
    let mut sm_multi = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let p1 = DomSnapshot {
        url: "https://gemini.google.com/app/after-failed-multi".to_string(),
        is_generating: true,
        completion_confirmed: Some(false),
        turn_id: Some("turn-19".to_string()),
        response_blocks_html: vec![
            "<p>Block one.</p>".to_string(),
            "<p>Block two growing...</p>".to_string(),
        ],
        ..Default::default()
    };
    assert_eq!(
        sm_multi.step(&p1),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk("Block one.".to_string())])
    );

    let p2 = DomSnapshot {
        response_blocks_html: vec![
            "<p>Block one.</p>".to_string(),
            "<p>Block two finalized.</p>".to_string(),
            "<p>Final tail block.</p>".to_string(),
        ],
        ..p1.clone()
    };
    assert_eq!(
        sm_multi.step(&p2),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "\n\nBlock two finalized.".to_string()
        )])
    );

    let settled = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        ..p2
    };
    for _ in 1..DEFAULT_STABLE_POLLS {
        assert_eq!(sm_multi.step(&settled), StepOutcome::Continue(vec![]));
    }
    match sm_multi.step(&settled) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\nFinal tail block.".to_string()
                )]
            );
            assert_eq!(
                full_markdown,
                "Block one.\n\nBlock two finalized.\n\nFinal tail block."
            );
        }
        other => panic!("expected Done with flushed final tail block, got {:?}", other),
    }
}

#[test]
fn parse_helpers_handle_empty_turn_id_and_turn_error() {
    let baseline = parse_turn_baseline_value(&json!({
        "turnCount": 17,
        "userTurnCount": 17,
        "responseCount": 16,
        "lastTurnId": "",
        "stopVisible": false,
        "isGenerating": false
    }));
    assert_eq!(baseline.last_turn_id, None);
    assert!(!baseline.is_generating);

    let probe = parse_submit_probe_value(&json!({
        "turnCount": 17,
        "userTurnCount": 17,
        "responseCount": 16,
        "lastTurnId": "   ",
        "stopVisible": false,
        "isGenerating": false,
        "composerTextNonEmpty": true,
        "attachmentPreviewCount": 0,
        "sendEnabled": true
    }));
    assert_eq!(probe.last_turn_id, None);

    let snap = parse_snapshot_value(&json!({
        "url": "https://gemini.google.com/app/test",
        "isGenerating": false,
        "completionConfirmed": false,
        "turnId": "",
        "turnError": "  Can't reach Gemini.  "
    }));
    assert_eq!(snap.turn_id, None);
    assert_eq!(snap.turn_error.as_deref(), Some("Can't reach Gemini."));
}
