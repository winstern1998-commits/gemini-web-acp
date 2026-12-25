use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::build_chrome_launch_args;
use gemini_web_acp::state_machine::{
    looks_like_truncated_tail, CaptureEvent, ConfirmationCard, DomSnapshot,
    ResponseCaptureMachine, StepOutcome, DEFAULT_STABLE_POLLS, DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS,
    DEFAULT_UNCONFIRMED_SETTLE_POLLS,
};
use std::collections::HashSet;
use std::path::Path;

#[test]
fn default_stable_polls_captures_delayed_tail_chunk_arriving_on_poll_6() {
    assert_eq!(DEFAULT_STABLE_POLLS, 10);
    assert!(DEFAULT_UNCONFIRMED_SETTLE_POLLS >= DEFAULT_STABLE_POLLS);
    assert_eq!(DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS, 10);

    let mut sm = ResponseCaptureMachine::new(DeliveryMode::Stream);

    // Initial chunk arrives with a complete-looking sentence, then pauses for 5 polls
    // (simulating Chromium's ~1000ms background tab timer throttle).
    let partial_snap = DomSnapshot {
        url: "https://gemini.google.com/app/bg-throttle-test".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-1".to_string()),
        response_blocks_html: vec!["<p>第一段结论已经完成。</p>".to_string()],
        ..Default::default()
    };

    for poll in 1..=5 {
        assert_eq!(
            sm.step(&partial_snap),
            StepOutcome::Continue(vec![]),
            "must NOT settle on poll {} under DEFAULT_STABLE_POLLS = 10",
            poll
        );
    }

    // Poll 6: delayed tail paragraph arrives!
    let full_snap = DomSnapshot {
        response_blocks_html: vec![
            "<p>第一段结论已经完成。</p>".to_string(),
            "<p>第二段补充建议也完整到达。</p>".to_string(),
        ],
        ..partial_snap.clone()
    };

    for poll in 1..DEFAULT_STABLE_POLLS {
        assert_eq!(
            sm.step(&full_snap),
            StepOutcome::Continue(vec![]),
            "should wait for {} stable polls after poll 6 update (at poll {})",
            DEFAULT_STABLE_POLLS,
            poll
        );
    }

    match sm.step(&full_snap) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![
                    CaptureEvent::MessageChunk("第一段结论已经完成。".to_string()),
                    CaptureEvent::MessageChunk("\n\n第二段补充建议也完整到达。".to_string()),
                ]
            );
            assert_eq!(
                full_markdown,
                "第一段结论已经完成。\n\n第二段补充建议也完整到达。"
            );
        }
        other => panic!("expected Done with full delayed tail, got {:?}", other),
    }
}

#[test]
fn looks_like_truncated_tail_positive_and_negative_cases() {
    // Positive cases (real-world mid-sentence / mid-token cutoffs)
    assert!(looks_like_truncated_tail("推荐电源方案 (500W 全模组 +"));
    assert!(looks_like_truncated_tail("验收结论：PASS（0 Blocker / 0 Major /"));
    assert!(looks_like_truncated_tail("倾向在闲鱼淘高性价比一线大厂二手或库存件，"));
    assert!(looks_like_truncated_tail("这里有未闭合的 **加粗文本"));
    assert!(looks_like_truncated_tail("执行命令 `cargo test --all-targets"));
    assert!(looks_like_truncated_tail("示例代码：\n```rust\nfn main() {\n    println!(\"hi\");"));
    assert!(looks_like_truncated_tail("他说：“今天准备升级"));
    assert!(looks_like_truncated_tail("进入「配置页面"));
    assert!(looks_like_truncated_tail("参考《深入理解计算机系统"));
    assert!(looks_like_truncated_tail("下一步流程 ->"));
    assert!(looks_like_truncated_tail("注意："));
    assert!(looks_like_truncated_tail("items: a, b,"));
    assert!(looks_like_truncated_tail("关键结论——"));

    // Negative cases (complete endings)
    assert!(!looks_like_truncated_tail(""));
    assert!(!looks_like_truncated_tail("   \n  "));
    assert!(!looks_like_truncated_tail("配置方案已完成（500W 全模组 + 金牌认证）。"));
    assert!(!looks_like_truncated_tail("All checks passed (0 Blocker / 0 Major)."));
    assert!(!looks_like_truncated_tail("Everything looks good!"));
    assert!(!looks_like_truncated_tail("需要我继续吗？"));
    assert!(!looks_like_truncated_tail("Do you want to proceed?"));
    assert!(!looks_like_truncated_tail("已启用 **安全模式** 和 `cargo test` 验证。"));
    assert!(!looks_like_truncated_tail("他说：“已经全部完成”"));
    assert!(!looks_like_truncated_tail("参考《Rust 程序设计语言》和「官方文档」"));
    assert!(!looks_like_truncated_tail("示例代码：\n```rust\nfn main() {}\n```"));
    assert!(!looks_like_truncated_tail("Inline code with symbol: `a + b (`"));
}

#[test]
fn truncated_tail_grace_window_captures_late_chunk_on_poll_14_and_settles_if_unchanged() {
    // Case A: Late chunk arrives on poll 14 while truncated-tail grace window is active
    let mut sm = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let truncated_snap = DomSnapshot {
        url: "https://gemini.google.com/app/grace-late".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-grace-1".to_string()),
        response_blocks_html: vec!["<p>验收结论：PASS（0 Blocker / 0 Major /</p>".to_string()],
        ..Default::default()
    };

    for poll in 1..=13 {
        assert_eq!(
            sm.step(&truncated_snap),
            StepOutcome::Continue(vec![]),
            "truncated tail must stay open through poll {} (within 10 + 10 grace window)",
            poll
        );
    }

    // Poll 14: final tail arrives and closes the parenthesis + period
    let completed_snap = DomSnapshot {
        response_blocks_html: vec![
            "<p>验收结论：PASS（0 Blocker / 0 Major / 0 Minor）。</p>".to_string(),
        ],
        ..truncated_snap.clone()
    };

    for _ in 1..DEFAULT_STABLE_POLLS {
        assert_eq!(sm.step(&completed_snap), StepOutcome::Continue(vec![]));
    }
    match sm.step(&completed_snap) {
        StepOutcome::Done { full_markdown, .. } => {
            assert_eq!(full_markdown, "验收结论：PASS（0 Blocker / 0 Major / 0 Minor）。");
        }
        other => panic!("expected Done with completed tail, got {:?}", other),
    }

    // Case B: Bounded grace — if the model genuinely ended with a colon/symbol and text
    // never changes again, it MUST still settle cleanly after DEFAULT_STABLE_POLLS +
    // DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS (never hang).
    let mut sm_bounded = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let colon_end_snap = DomSnapshot {
        url: "https://gemini.google.com/app/grace-bounded".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-grace-2".to_string()),
        response_blocks_html: vec!["<p>如下：</p>".to_string()],
        ..Default::default()
    };

    let expected_total = DEFAULT_STABLE_POLLS + DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS;
    for poll in 1..expected_total {
        assert_eq!(
            sm_bounded.step(&colon_end_snap),
            StepOutcome::Continue(vec![]),
            "should wait through grace poll {}/{}",
            poll,
            expected_total
        );
    }
    match sm_bounded.step(&colon_end_snap) {
        StepOutcome::Done { full_markdown, .. } => {
            assert_eq!(full_markdown, "如下：");
        }
        other => panic!(
            "must settle cleanly after bounded grace window ({} polls), got {:?}",
            expected_total, other
        ),
    }
}

#[test]
fn confirmation_card_still_triggers_promptly_under_default_stable_polls() {
    let card = ConfirmationCard::new(
        "Http Only Sandbox Bridge",
        "Allow Gemini to run exec_command?",
        "Allow once",
        "Don't allow",
        Some("confirmation-secondary-button-1".to_string()),
        Some("confirmation-secondary-button-0".to_string()),
    )
    .with_card_index(Some(0));

    // 1. Not generating: triggers on poll 2 (NOT poll 10)
    let mut sm_idle = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let snap_idle = DomSnapshot {
        url: "https://gemini.google.com/app/card-fast-1".to_string(),
        is_generating: false,
        completion_confirmed: Some(true),
        turn_id: Some("turn-card-1".to_string()),
        active_confirmation_card: Some(card.clone()),
        ..Default::default()
    };
    assert_eq!(sm_idle.step(&snap_idle), StepOutcome::Continue(vec![]));
    assert!(
        matches!(
            sm_idle.step(&snap_idle),
            StepOutcome::ConfirmationRequired { .. }
        ),
        "idle confirmation card must trigger on poll 2 under default machine"
    );

    // 2. Generating: triggers on poll 3 (NOT poll 10)
    let mut sm_gen = ResponseCaptureMachine::new(DeliveryMode::Stream);
    let snap_gen = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        ..snap_idle
    };
    assert_eq!(sm_gen.step(&snap_gen), StepOutcome::Continue(vec![]));
    assert_eq!(sm_gen.step(&snap_gen), StepOutcome::Continue(vec![]));
    assert!(
        matches!(
            sm_gen.step(&snap_gen),
            StepOutcome::ConfirmationRequired { .. }
        ),
        "generating confirmation card must trigger on poll 3 under default machine"
    );
}

#[test]
fn chrome_launch_args_include_all_anti_throttling_flags_without_duplicates() {
    let profile = Path::new(r"C:\Users\Test\AppData\Local\gemini-web-acp\chrome-profile");
    let args = build_chrome_launch_args(9223, profile, "https://gemini.google.com/app");

    assert!(args.contains(&"--remote-debugging-port=9223".to_string()));
    assert!(args
        .iter()
        .any(|a| a.starts_with("--user-data-dir=") && a.contains("chrome-profile")));
    assert!(args.contains(&"--disable-background-timer-throttling".to_string()));
    assert!(args.contains(&"--disable-backgrounding-occluded-windows".to_string()));
    assert!(args.contains(&"--disable-renderer-backgrounding".to_string()));
    assert_eq!(
        args.last().map(|s| s.as_str()),
        Some("https://gemini.google.com/app")
    );

    let unique: HashSet<&String> = args.iter().collect();
    assert_eq!(unique.len(), args.len(), "launch args must have no duplicates");
}
