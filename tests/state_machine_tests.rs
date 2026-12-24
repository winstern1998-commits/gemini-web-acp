use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome,
};

#[test]
fn two_phase_thinking_timeline_then_streamed_deltas() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    // Poll 1: Thinking heading + first step + hidden tool badge
    let s1 = DomSnapshot {
        url: "https://gemini.google.com/app/chat123".to_string(),
        is_generating: true,
        thought_heading: Some("Thinking Process".to_string()),
        thought_items: vec![
            "Inspecting workspace context".to_string(),
            "[Tool] Http Only Sandbox Bridge".to_string(),
        ],
        thought_complete: false,
        response_html: String::new(),
        auth_blocked: None,
    };
    let out1 = sm.step(&s1);
    assert_eq!(
        out1,
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Thinking Process\n".to_string()),
            CaptureEvent::ThoughtChunk("Inspecting workspace context\n".to_string()),
            CaptureEvent::ThoughtChunk("[Tool] Http Only Sandbox Bridge\n".to_string()),
        ])
    );

    // Poll 2: Duplicate steps ignored; new step + Complete emitted; answer starts streaming
    let s2 = DomSnapshot {
        url: "https://gemini.google.com/app/chat123".to_string(),
        is_generating: true,
        thought_heading: Some("Thinking Process".to_string()),
        thought_items: vec![
            "Inspecting workspace context".to_string(),
            "[Tool] Http Only Sandbox Bridge".to_string(),
            "Drafting final answer".to_string(),
        ],
        thought_complete: true,
        response_html: "<p>Hello</p>".to_string(),
        auth_blocked: None,
    };
    let out2 = sm.step(&s2);
    assert_eq!(
        out2,
        StepOutcome::Continue(vec![
            CaptureEvent::ThoughtChunk("Drafting final answer\n".to_string()),
            CaptureEvent::ThoughtChunk("Complete\n".to_string()),
            CaptureEvent::MessageChunk("Hello".to_string()),
        ])
    );

    // Poll 3: Answer extends strictly -> only delta emitted
    let s3 = DomSnapshot {
        response_html: "<p>Hello world!</p>".to_string(),
        ..s2.clone()
    };
    assert_eq!(
        sm.step(&s3),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(" world!".to_string())])
    );

    // Poll 4 & 5: Generation stops and stabilizes across 2 polls -> Done
    let s4 = DomSnapshot {
        is_generating: false,
        ..s3.clone()
    };
    assert_eq!(sm.step(&s4), StepOutcome::Continue(vec![]));

    let out5 = sm.step(&s4);
    match out5 {
        StepOutcome::Done {
            events,
            full_markdown,
            thoughts,
        } => {
            assert!(events.is_empty());
            assert_eq!(full_markdown, "Hello world!");
            assert_eq!(
                thoughts,
                vec![
                    "Thinking Process",
                    "Inspecting workspace context",
                    "[Tool] Http Only Sandbox Bridge",
                    "Drafting final answer",
                    "Complete",
                ]
            );
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn stream_mode_protects_against_dom_reflow_duplication() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    // Initial emission
    let s1 = DomSnapshot {
        is_generating: true,
        response_html: "<p>Step 1: install rust</p>".to_string(),
        ..Default::default()
    };
    assert_eq!(
        sm.step(&s1),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "Step 1: install rust".to_string()
        )])
    );

    // DOM reflow rewrites earlier prefix (e.g., bold formatting applied retroactively)
    let s2 = DomSnapshot {
        is_generating: true,
        response_html: "<p><strong>Step 1:</strong> install rust and run tests</p>".to_string(),
        ..Default::default()
    };
    // Must NOT emit duplicate or garbled partial text
    assert_eq!(sm.step(&s2), StepOutcome::Continue(vec![]));

    // Generation completes and stabilizes
    let s3 = DomSnapshot {
        is_generating: false,
        ..s2.clone()
    };
    assert_eq!(sm.step(&s3), StepOutcome::Continue(vec![]));
    match sm.step(&s3) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert!(events.is_empty(), "should not duplicate reflowed text");
            assert_eq!(full_markdown, "**Step 1:** install rust and run tests");
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn final_mode_emits_complete_markdown_once_after_stabilization() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Final, 2);

    let s1 = DomSnapshot {
        is_generating: true,
        response_html: "<p>Part 1</p>".to_string(),
        ..Default::default()
    };
    assert_eq!(sm.step(&s1), StepOutcome::Continue(vec![]));

    let s2 = DomSnapshot {
        is_generating: false,
        response_html: "<p>Part 1 and Part 2</p>".to_string(),
        ..Default::default()
    };
    assert_eq!(sm.step(&s2), StepOutcome::Continue(vec![]));

    match sm.step(&s2) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk("Part 1 and Part 2".to_string())]
            );
            assert_eq!(full_markdown, "Part 1 and Part 2");
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn detects_auth_or_verification_required_immediately() {
    let mut sm = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let snap = DomSnapshot {
        url: "https://accounts.google.com/v3/signin".to_string(),
        auth_blocked: Some("Redirected to authentication URL: accounts.google.com".to_string()),
        ..Default::default()
    };
    assert_eq!(
        sm.step(&snap),
        StepOutcome::AuthRequired(
            "Redirected to authentication URL: accounts.google.com".to_string()
        )
    );
}

#[test]
fn does_not_prematurely_finish_empty_during_thinking_to_answer_transition() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    // Phase 1: thinking heading appears, generating
    let s1 = DomSnapshot {
        is_generating: true,
        thought_heading: Some("Gemini greeted the user and requested further instructions.".to_string()),
        thought_complete: true,
        response_html: String::new(),
        ..Default::default()
    };
    let out1 = sm.step(&s1);
    assert!(matches!(out1, StepOutcome::Continue(_)));

    // Brief 3-poll gap where is_generating flickers false BEFORE answer DOM renders
    let gap = DomSnapshot {
        is_generating: false,
        thought_heading: Some("Gemini greeted the user and requested further instructions.".to_string()),
        thought_complete: true,
        response_html: String::new(),
        ..Default::default()
    };
    for _ in 0..5 {
        assert!(
            matches!(sm.step(&gap), StepOutcome::Continue(_)),
            "must NOT prematurely complete with empty response during short transition gap"
        );
    }

    // Phase 2: answer arrives and settles
    let answer = DomSnapshot {
        is_generating: false,
        thought_heading: Some("Gemini greeted the user and requested further instructions.".to_string()),
        thought_complete: true,
        response_html: "<p>测试通过</p>".to_string(),
        ..Default::default()
    };
    assert_eq!(
        sm.step(&answer),
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk("测试通过".to_string())])
    );
    match sm.step(&answer) {
        StepOutcome::Done { full_markdown, .. } => assert_eq!(full_markdown, "测试通过"),
        other => panic!("expected Done with 测试通过, got {:?}", other),
    }
}
