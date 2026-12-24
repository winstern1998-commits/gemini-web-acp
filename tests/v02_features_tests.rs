use gemini_web_acp::acp::{
    decode_base64, extract_prompt_payload, materialize_images, ImageAttachment,
};
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    pick_available_cdp_port, resolve_max_open_tabs, DeliveryMode, ModelChoice,
    DEFAULT_MAX_OPEN_TABS,
};
use gemini_web_acp::lock::FileLock;
use gemini_web_acp::session::{SessionStore, TurnRecord};
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome,
};
use gemini_web_acp::tab_pool::{select_tabs_to_evict, ManagedTab, ManagedTabStore};
use serde_json::json;
use std::collections::HashSet;
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;

const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADUlEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

#[test]
fn parses_v02_flags_and_resolves_max_open_tabs_priority() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        resolve_max_open_tabs(None, None, tmp.path()),
        DEFAULT_MAX_OPEN_TABS
    );

    std::fs::write(
        tmp.path().join("config.json"),
        r#"{"cdp_url": "http://127.0.0.1:9223", "max_open_tabs": 4}"#,
    )
    .unwrap();
    assert_eq!(resolve_max_open_tabs(None, None, tmp.path()), 4);
    assert_eq!(resolve_max_open_tabs(None, Some(8), tmp.path()), 8);
    assert_eq!(resolve_max_open_tabs(Some(3), Some(8), tmp.path()), 3);

    let cmd = parse_args([
        "gemini-web-acp",
        "--acp",
        "--no-auto-launch",
        "--turn-timeout-secs",
        "1200",
        "--max-open-tabs",
        "5",
        "--data-dir",
        tmp.path().to_str().unwrap(),
    ])
    .unwrap();

    match cmd {
        Command::Acp(a) => {
            assert!(!a.auto_launch);
            assert_eq!(a.turn_timeout_secs, 1200);
            assert_eq!(a.max_open_tabs, 5);
        }
        other => panic!("expected Acp, got {:?}", other),
    }
}

#[test]
fn port_picker_falls_back_when_preferred_port_is_occupied() {
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();
    let picked = pick_available_cdp_port(occupied_port);
    assert_ne!(picked, occupied_port);
    assert!((9223..=9322).contains(&picked));
}

#[test]
fn file_lock_blocks_second_holder_and_recovers_stale_locks() {
    let tmp = TempDir::new().unwrap();
    let lock_path = tmp.path().join("test.lock");

    let guard = FileLock::acquire(&lock_path, Duration::from_secs(1), Duration::from_secs(60))
        .expect("first lock should succeed");
    assert!(lock_path.exists());

    // Second acquire must time out while first holds it
    let err = FileLock::acquire(&lock_path, Duration::from_millis(120), Duration::from_secs(60));
    assert!(err.is_err());

    drop(guard);
    assert!(!lock_path.exists());

    // Stale lock recovery (stale_after = 0)
    std::fs::write(&lock_path, "pid=999999\n").unwrap();
    let recovered = FileLock::acquire(&lock_path, Duration::from_secs(1), Duration::ZERO)
        .expect("stale lock should be recovered");
    drop(recovered);
    assert!(!lock_path.exists());
}

#[test]
fn extracts_and_materializes_acp_image_blocks_with_temp_cleanup() {
    let tmp = TempDir::new().unwrap();
    let local_img = tmp.path().join("sample.jpg");
    std::fs::write(&local_img, b"\xff\xd8\xff\xe0dummy").unwrap();
    let local_uri = format!(
        "file:///{}",
        local_img.to_string_lossy().replace('\\', "/")
    );

    let blocks = json!([
        { "type": "text", "text": "Describe these images" },
        {
            "type": "image",
            "mimeType": "image/png",
            "data": format!("data:image/png;base64,{}", TINY_PNG_B64)
        },
        {
            "type": "resource_link",
            "name": "sample.jpg",
            "uri": local_uri,
            "mimeType": "image/jpeg"
        },
        {
            "type": "resource",
            "resource": {
                "uri": "file:///inline.webp",
                "mimeType": "image/webp",
                "blob": TINY_PNG_B64
            }
        }
    ]);

    let payload = extract_prompt_payload(Some(&blocks));
    assert_eq!(payload.text, "Describe these images");
    assert_eq!(payload.images.len(), 3);
    assert!(matches!(
        &payload.images[0],
        ImageAttachment::Base64 { mime_type, .. } if mime_type == "image/png"
    ));
    assert!(matches!(
        &payload.images[1],
        ImageAttachment::LocalPath { path, .. } if *path == local_img
    ));
    assert!(matches!(
        &payload.images[2],
        ImageAttachment::Base64 { mime_type, .. } if mime_type == "image/webp"
    ));

    // Verify base64 decode produces valid PNG magic header
    let decoded = decode_base64(TINY_PNG_B64).unwrap();
    assert_eq!(&decoded[..4], b"\x89PNG");

    let temp_paths: Vec<PathBuf>;
    {
        let mat = materialize_images(&payload.images).unwrap();
        assert_eq!(mat.file_paths.len(), 3);
        assert!(mat.file_paths[0].ends_with(".png"));
        assert_eq!(PathBuf::from(&mat.file_paths[1]), local_img);
        assert!(mat.file_paths[2].ends_with(".webp"));
        for p in &mat.file_paths {
            assert!(PathBuf::from(p).exists(), "expected file to exist: {}", p);
        }
        temp_paths = vec![
            PathBuf::from(&mat.file_paths[0]),
            PathBuf::from(&mat.file_paths[2]),
        ];
    }
    // Temp materialized files are deleted on Drop; original local image remains untouched
    assert!(!temp_paths[0].exists());
    assert!(!temp_paths[1].exists());
    assert!(local_img.exists());
}

#[test]
fn lru_eviction_closes_oldest_idle_managed_tabs_only() {
    let managed = vec![
        ManagedTab {
            target_id: "tab-busy-oldest".to_string(),
            session_id: "s1".to_string(),
            url: "https://gemini.google.com/app/1".to_string(),
            last_used_ms: 100,
            busy: true, // MUST NOT be evicted even though oldest!
        },
        ManagedTab {
            target_id: "tab-idle-old".to_string(),
            session_id: "s2".to_string(),
            url: "https://gemini.google.com/app/2".to_string(),
            last_used_ms: 200,
            busy: false,
        },
        ManagedTab {
            target_id: "tab-idle-mid".to_string(),
            session_id: "s3".to_string(),
            url: "https://gemini.google.com/app/3".to_string(),
            last_used_ms: 300,
            busy: false,
        },
        ManagedTab {
            target_id: "tab-idle-new".to_string(),
            session_id: "s4".to_string(),
            url: "https://gemini.google.com/app/4".to_string(),
            last_used_ms: 400,
            busy: false,
        },
        ManagedTab {
            target_id: "tab-dead".to_string(),
            session_id: "s5".to_string(),
            url: "https://gemini.google.com/app/5".to_string(),
            last_used_ms: 50,
            busy: false, // Not in live_target_ids -> ignored
        },
    ];

    let live: HashSet<String> = [
        "tab-busy-oldest",
        "tab-idle-old",
        "tab-idle-mid",
        "tab-idle-new",
        "user-unmanaged-tab-1",
        "user-unmanaged-tab-2",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    // Cap = 3 managed tabs; currently 4 live managed tabs -> adding 1 needs 2 evicted
    let evict = select_tabs_to_evict(&managed, &live, 3);
    assert_eq!(evict, vec!["tab-idle-old", "tab-idle-mid"]);
    assert!(!evict.contains(&"tab-busy-oldest".to_string()));
    assert!(!evict.contains(&"user-unmanaged-tab-1".to_string()));

    // Verify ManagedTabStore persistence roundtrip
    let tmp = TempDir::new().unwrap();
    let store = ManagedTabStore::new(tmp.path());
    store
        .upsert("t1", "s1", "https://gemini.google.com/app/a", true, None)
        .unwrap();
    store
        .set_busy("t1", false, Some("https://gemini.google.com/app/a1"))
        .unwrap();
    let live2: HashSet<String> = ["t1".to_string()].into_iter().collect();
    let found = store.find_live_tab_for_session("s1", &live2).unwrap();
    assert!(!found.busy);
    assert_eq!(found.url, "https://gemini.google.com/app/a1");
}

#[test]
fn concurrent_session_store_merges_without_clobbering_other_sessions() {
    let tmp = TempDir::new().unwrap();
    let store_a = SessionStore::new(tmp.path()).unwrap();
    let store_b = SessionStore::new(tmp.path()).unwrap();

    // Two concurrent "processes" create distinct sessions in the same data_dir
    let mut s_a = store_a.create("D:/projA".to_string(), ModelChoice::Neon).unwrap();
    let mut s_b = store_b.create("D:/projB".to_string(), ModelChoice::Carbon).unwrap();

    // Update both sessions via independent store instances
    s_a.conversation_url = Some("https://gemini.google.com/app/aaa".to_string());
    s_a.history.push(TurnRecord {
        user: "hi A".to_string(),
        thoughts: vec![],
        assistant: "hello A".to_string(),
        timestamp_secs: 100,
    });
    store_a.save(&s_a).unwrap();

    s_b.conversation_url = Some("https://gemini.google.com/app/bbb".to_string());
    s_b.history.push(TurnRecord {
        user: "hi B".to_string(),
        thoughts: vec![],
        assistant: "hello B".to_string(),
        timestamp_secs: 101,
    });
    store_b.save(&s_b).unwrap();

    // Stale overwrite of s_a without history/url must NOT erase committed url/history
    let mut stale_a = s_a.clone();
    stale_a.conversation_url = None;
    stale_a.history.clear();
    store_a.save(&stale_a).unwrap();

    let loaded_a = store_b.load(&s_a.session_id).unwrap().unwrap();
    let loaded_b = store_a.load(&s_b.session_id).unwrap().unwrap();
    assert_eq!(
        loaded_a.conversation_url.as_deref(),
        Some("https://gemini.google.com/app/aaa")
    );
    assert_eq!(loaded_a.history.len(), 1);
    assert_eq!(
        loaded_b.conversation_url.as_deref(),
        Some("https://gemini.google.com/app/bbb")
    );
    assert_eq!(loaded_b.history.len(), 1);
}

#[test]
fn long_running_multistep_thinking_pause_never_prematurely_settles_empty() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);

    // Phase 1: thinking step 1
    let step1 = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        thought_heading: Some("Step 1: Running sandbox tool".to_string()),
        thought_items: vec!["[Tool] Http Only Sandbox Bridge".to_string()],
        ..Default::default()
    };
    assert!(matches!(sm.step(&step1), StepOutcome::Continue(_)));

    // Simulate 40 consecutive polls (8+ seconds) of quiet gap between tool steps where
    // is_generating flickers false, markdown is empty, and completion_confirmed == Some(false)
    let tool_pause = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(false),
        thought_heading: Some("Step 1: Running sandbox tool".to_string()),
        thought_items: vec!["[Tool] Http Only Sandbox Bridge".to_string()],
        ..Default::default()
    };
    for _ in 0..40 {
        assert_eq!(
            sm.step(&tool_pause),
            StepOutcome::Continue(vec![]),
            "must never prematurely settle empty during multi-step thinking/tool workflow"
        );
    }

    // Final answer arrives and completion_confirmed becomes Some(true)
    let done = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        thought_complete: true,
        response_blocks_html: vec!["<p>全部 3 步工具执行完成。</p>".to_string()],
        ..Default::default()
    };
    let out1 = sm.step(&done);
    assert!(matches!(out1, StepOutcome::Continue(_)));
    match sm.step(&done) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk(
                    "全部 3 步工具执行完成。".to_string()
                )]
            );
            assert_eq!(full_markdown, "全部 3 步工具执行完成。");
        }
        other => panic!("expected Done, got {:?}", other),
    }
}
