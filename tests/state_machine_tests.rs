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
        ..Default::default()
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
        ..Default::default()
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

#[test]
fn safe_block_boundary_streaming_seals_intro_and_emits_full_6x7_table_intact() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    // Poll 1: Block 0 is still actively growing mid-bold -> MUST stay buffered (0 message chunks)
    let p1 = DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![
            r#"<p><span>当前 <b>Http Only</b></span></p>"#.to_string(),
        ],
        ..Default::default()
    };
    assert_eq!(sm.step(&p1), StepOutcome::Continue(vec![]));

    // Poll 2: Block 0 finishes and Block 1 (table) begins with ONLY 2 header columns ->
    // Block 0 is now sealed and streams immediately; partial 2-column table stays buffered!
    let full_intro_html = r#"<p><span>当前 <b>Http Only Sandbox Bridge</b> 共注册了 <b>7 个节点</b>，其中 <b>3 个在线</b>、<b>4 个离线</b>：</span></p>"#;
    let partial_table_html = r#"<table><thead><tr><th>节点 ID (<code>node_id</code>)</th><th>状态</th></tr></thead></table>"#;
    let p2 = DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![
            full_intro_html.to_string(),
            partial_table_html.to_string(),
        ],
        ..Default::default()
    };
    let out2 = sm.step(&p2);
    assert_eq!(
        out2,
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "当前 **Http Only Sandbox Bridge** 共注册了 **7 个节点**，其中 **3 个在线**、**4 个离线**：".to_string()
        )])
    );

    // Poll 3: Table expands to all 6 columns and 7 data rows (still generating as last block) -> still buffered
    let mut rows = String::new();
    for i in 1..=7 {
        let status = if i <= 3 { "🟢 在线" } else { "⚪ 离线" };
        rows.push_str(&format!(
            "<tr><td><p><code>node-{i}</code></p></td><td><p>{status}</p></td><td><p>Linux (<code>x86_64</code>)</p></td><td><p><code>/root</code></p></td><td><p><code>0.3.0</code></p></td><td><p>{i} 秒前</p></td></tr>"
        ));
    }
    let full_table_html = format!(
        r#"<table><thead><tr><th>节点 ID (<code>node_id</code>)</th><th>状态</th><th>环境 / 硬件</th><th>默认目录</th><th>Worker 版本</th><th>最近心跳</th></tr></thead><tbody>{}</tbody></table>"#,
        rows
    );
    let p3 = DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![
            full_intro_html.to_string(),
            full_table_html.clone(),
        ],
        ..Default::default()
    };
    assert_eq!(sm.step(&p3), StepOutcome::Continue(vec![]));

    // Poll 4: Block 2 (closing question) begins -> Block 1 (complete 6x7 table) is now sealed & streams intact!
    let closing_html = r#"<p><span>需要我对其中某个在线节点执行命令或查看状态吗？</span></p>"#;
    let p4 = DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![
            full_intro_html.to_string(),
            full_table_html.clone(),
            closing_html.to_string(),
        ],
        ..Default::default()
    };
    let out4 = sm.step(&p4);
    let table_chunk = match out4 {
        StepOutcome::Continue(ev) => {
            assert_eq!(ev.len(), 1);
            match &ev[0] {
                CaptureEvent::MessageChunk(s) => s.clone(),
                other => panic!("expected MessageChunk, got {:?}", other),
            }
        }
        other => panic!("expected Continue with sealed table, got {:?}", other),
    };
    assert!(table_chunk.starts_with("\n\n| 节点 ID (`node_id`) | 状态 | 环境 / 硬件 | 默认目录 | Worker 版本 | 最近心跳 |"));
    for i in 1..=7 {
        assert!(table_chunk.contains(&format!("| `node-{}` |", i)), "missing row {}", i);
    }

    // Polls 5 & 6: Generation finishes and stabilizes -> Block 2 emits cleanly on Done!
    let settled = DomSnapshot {
        is_generating: false,
        ..p4.clone()
    };
    assert_eq!(sm.step(&settled), StepOutcome::Continue(vec![]));
    match sm.step(&settled) {
        StepOutcome::Done { events, full_markdown, .. } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "\n\n需要我对其中某个在线节点执行命令或查看状态吗？".to_string()
                )]
            );
            assert!(!full_markdown.contains("****"));
            assert!(full_markdown.contains("当前 **Http Only Sandbox Bridge** 共注册了 **7 个节点**"));
            assert!(full_markdown.contains("| `node-7` | ⚪ 离线 |"));
            assert!(full_markdown.ends_with("需要我对其中某个在线节点执行命令或查看状态吗？"));
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn mid_table_streaming_pause_without_completion_bar_does_not_truncate() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    let intro = r#"<p>当前节点列表与刚才一致，共 <b>7 个节点</b>（<b>3 个在线</b>、<b>4 个离线</b>）：</p>"#;
    let partial_3_rows = r#"<table><thead><tr><th>节点 ID</th><th>状态</th><th>环境</th><th>目录</th><th>版本</th><th>心跳</th></tr></thead><tbody>
        <tr><td><code>node-1</code></td><td>🟢 在线</td><td>Linux</td><td>/root</td><td>0.3.0</td><td>6s</td></tr>
        <tr><td><code>node-2</code></td><td>🟢 在线</td><td>K8s</td><td>/root</td><td>0.3.0</td><td>17s</td></tr>
        <tr><td><code>dorm-nas</code></td><td>🟢 在线</td><td>Linux</td><td></td><td></td><td></td></tr>
    </tbody></table>"#;

    // Poll 1: generating, intro + partial 3-row table -> intro emits, partial table stays buffered
    let p1 = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        response_blocks_html: vec![intro.to_string(), partial_3_rows.to_string()],
        ..Default::default()
    };
    let out1 = sm.step(&p1);
    assert_eq!(
        out1,
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "当前节点列表与刚才一致，共 **7 个节点**（**3 个在线**、**4 个离线**）：".to_string()
        )])
    );

    // Polls 2..7: Brief mid-table pause where is_generating flickers false for 6 polls,
    // BUT action bar / settled status is NOT present (completion_confirmed == Some(false)) -> MUST NOT finish!
    let paused = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(false),
        response_blocks_html: vec![intro.to_string(), partial_3_rows.to_string()],
        ..Default::default()
    };
    for _ in 0..6 {
        assert_eq!(
            sm.step(&paused),
            StepOutcome::Continue(vec![]),
            "must NOT prematurely finish mid-table while completion_confirmed is false"
        );
    }

    // Resume: full 7 rows + closing sentence arrive and completion_confirmed becomes Some(true)
    let mut rows = String::new();
    for i in 1..=7 {
        rows.push_str(&format!(
            "<tr><td><code>node-{i}</code></td><td>在线</td><td>Linux</td><td>/root</td><td>0.5.0</td><td>{i}s</td></tr>"
        ));
    }
    let full_table = format!(
        "<table><thead><tr><th>节点 ID</th><th>状态</th><th>环境</th><th>目录</th><th>版本</th><th>心跳</th></tr></thead><tbody>{}</tbody></table>",
        rows
    );
    let closing = r#"<p>需要我对其中一个在线节点执行命令或排查服务状态吗？</p>"#;
    let done_snap = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![intro.to_string(), full_table, closing.to_string()],
        ..Default::default()
    };
    assert_eq!(sm.step(&done_snap), StepOutcome::Continue(vec![]));
    match sm.step(&done_snap) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(events.len(), 2, "table + closing block should both emit");
            assert!(full_markdown.contains("| `node-7` |"));
            assert!(full_markdown.contains("需要我对其中一个在线节点执行命令或排查服务状态吗？"));
            assert!(!full_markdown.contains("****"));
        }
        other => panic!("expected Done with full 7-row table, got {:?}", other),
    }
}
