use gemini_web_acp::acp::{
    decode_base64, extract_prompt_payload, materialize_images, materialize_images_in_dir,
    ActiveCancelRegistry, ImageAttachment,
};
use gemini_web_acp::cli::{parse_args, Command, LaunchChromeArgs};
use gemini_web_acp::config::{
    is_local_port_free, load_persisted_config, pick_available_cdp_port, resolve_max_open_tabs,
    save_persisted_cdp_url, tcp_table_has_local_listener, DeliveryMode, ModelChoice,
    TcpListenerEntry, DEFAULT_MAX_OPEN_TABS,
};
use gemini_web_acp::gemini_web::run_launch_chrome;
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

    // Atomic save_persisted_cdp_url preserves existing max_open_tabs
    save_persisted_cdp_url(tmp.path(), "http://127.0.0.1:9225").unwrap();
    let cfg = load_persisted_config(tmp.path()).unwrap();
    assert_eq!(cfg.cdp_url.as_deref(), Some("http://127.0.0.1:9225"));
    assert_eq!(cfg.max_open_tabs, Some(4));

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
fn port_checker_detects_loopback_and_synthetic_wildcard_listeners_without_firewall_bind() {
    // 1. Real loopback 127.0.0.1 listener (never triggers Windows Defender Firewall popup)
    let occupied_v4 = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_v4 = occupied_v4.local_addr().unwrap().port();
    assert!(!is_local_port_free(port_v4));
    let picked = pick_available_cdp_port(port_v4);
    assert_ne!(picked, port_v4);
    assert!((9223..=9322).contains(&picked));

    // 2. Synthetic TCP table entries for IPv4 0.0.0.0, IPv6 [::], loopback 127.0.0.1 / [::1], and unrelated NIC IP
    let entries = vec![
        TcpListenerEntry {
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            port: 9222,
        },
        TcpListenerEntry {
            addr: std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
            port: 9224,
        },
        TcpListenerEntry {
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port: 9225,
        },
        TcpListenerEntry {
            addr: std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            port: 9226,
        },
        TcpListenerEntry {
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 50)),
            port: 9227,
        },
    ];
    assert!(tcp_table_has_local_listener(&entries, 9222));
    assert!(!tcp_table_has_local_listener(&entries, 9223));
    assert!(tcp_table_has_local_listener(&entries, 9224));
    assert!(tcp_table_has_local_listener(&entries, 9225));
    assert!(tcp_table_has_local_listener(&entries, 9226));
    assert!(!tcp_table_has_local_listener(&entries, 9227));
}

#[test]
fn os_kernel_file_lock_enforces_mutual_exclusion_and_releases_on_drop() {
    let tmp = TempDir::new().unwrap();
    let lock_path = tmp.path().join("kernel.lock");

    let guard = FileLock::acquire(&lock_path, Duration::from_secs(1))
        .expect("first OS lock should succeed");
    assert!(lock_path.exists());

    // Second acquire must block and time out while first holds OS lock
    let err = FileLock::acquire(&lock_path, Duration::from_millis(120));
    assert!(err.is_err(), "second lock must fail while first is held");

    drop(guard);
    // Lock file is intentionally NOT unlinked (prevents TOCTOU unlink races),
    // yet kernel lock is immediately released for the next acquirer!
    assert!(lock_path.exists());
    let second = FileLock::acquire(&lock_path, Duration::from_secs(1))
        .expect("lock must be immediately acquirable after drop");
    drop(second);
}

#[test]
fn active_cancel_registry_prevents_old_turn_from_clobbering_newer_turn() {
    let mut reg = ActiveCancelRegistry::default();

    let (old_tok, old_rx) = reg.register("sess-1");
    assert!(!*old_rx.borrow());

    // Newer turn starts on same session before older turn finishes cleanup -> cancels old_rx
    let (new_tok, new_rx) = reg.register("sess-1");
    assert!(*old_rx.borrow(), "newer turn registration should signal older turn");
    assert!(!*new_rx.borrow());

    // Older turn finishes cleanup and calls unregister with its stale token -> MUST NOT remove new_tok!
    assert!(!reg.unregister("sess-1", old_tok));
    assert!(reg.is_active("sess-1"));

    // Cancelling sess-1 must still reach the newer turn
    assert!(reg.cancel("sess-1"));
    assert!(*new_rx.borrow(), "newer turn must remain cancellable");

    // Newer turn unregisters cleanly with its own token
    assert!(reg.unregister("sess-1", new_tok));
    assert!(!reg.is_active("sess-1"));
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
    assert!(!temp_paths[0].exists());
    assert!(!temp_paths[1].exists());
    assert!(local_img.exists());
}

#[test]
fn materialize_images_cleans_up_earlier_temp_files_on_partial_failure() {
    let tmp = TempDir::new().unwrap();
    let imgs = vec![
        ImageAttachment::Base64 {
            data: TINY_PNG_B64.to_string(),
            mime_type: "image/png".to_string(),
        },
        ImageAttachment::Base64 {
            data: "!!!not-valid-base64!!!".to_string(),
            mime_type: "image/png".to_string(),
        },
    ];

    assert!(materialize_images_in_dir(&imgs, tmp.path()).is_err());

    let remaining: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    assert!(
        remaining.is_empty(),
        "partial failure leaked temp image files: {:?}",
        remaining
    );
}

#[test]
fn decode_base64_strictly_validates_padding() {
    assert_eq!(decode_base64("YQ==").unwrap(), b"a");
    assert_eq!(decode_base64("YWI=").unwrap(), b"ab");
    assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
    assert_eq!(decode_base64("YQ== \r\n ").unwrap(), b"a");

    // Reject pad > 2
    assert!(decode_base64("Y===").is_err());
    assert!(decode_base64("====").is_err());
    // Reject trailing data after a padded quartet
    assert!(decode_base64("YQ==YQ==").is_err());
    assert!(decode_base64("YWI=YWJj").is_err());
    // Reject incomplete padded quartet
    assert!(decode_base64("YQ=").is_err());
}

#[tokio::test]
async fn launch_chrome_failure_does_not_prematurely_write_config_json() {
    let tmp = TempDir::new().unwrap();
    let args = LaunchChromeArgs {
        cdp_url: "http://127.0.0.1:9299".to_string(),
        data_dir: tmp.path().to_path_buf(),
        chrome_path: Some(tmp.path().join("nonexistent-chrome.exe")),
        url: "https://gemini.google.com/app".to_string(),
        background: false,
    };
    assert!(run_launch_chrome(&args).await.is_err());
    assert!(
        !tmp.path().join("config.json").exists(),
        "config.json must not be written when Chrome fails to launch"
    );
}

#[test]
fn lru_eviction_closes_oldest_idle_managed_tabs_only() {
    let managed = vec![
        ManagedTab {
            target_id: "tab-busy-oldest".to_string(),
            session_id: "s1".to_string(),
            url: "https://gemini.google.com/app/1".to_string(),
            last_used_ms: 100,
            busy: true,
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
            busy: false,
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

    let evict = select_tabs_to_evict(&managed, &live, 3);
    assert_eq!(evict, vec!["tab-idle-old", "tab-idle-mid"]);
    assert!(!evict.contains(&"tab-busy-oldest".to_string()));
    assert!(!evict.contains(&"user-unmanaged-tab-1".to_string()));

    // Verify locked ManagedTabStore persistence roundtrip
    let tmp = TempDir::new().unwrap();
    let store = ManagedTabStore::new(tmp.path());
    store
        .upsert("t1", "s1", "https://gemini.google.com/app/a", true, None)
        .unwrap();
    store
        .set_busy("t1", false, Some("https://gemini.google.com/app/a1"))
        .unwrap();
    assert_eq!(store.list().len(), 1);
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

    let mut s_a = store_a.create("D:/projA".to_string(), ModelChoice::Neon).unwrap();
    let mut s_b = store_b.create("D:/projB".to_string(), ModelChoice::Carbon).unwrap();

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

    let step1 = DomSnapshot {
        is_generating: true,
        completion_confirmed: Some(false),
        thought_heading: Some("Step 1: Running sandbox tool".to_string()),
        thought_items: vec!["[Tool] Http Only Sandbox Bridge".to_string()],
        ..Default::default()
    };
    assert!(matches!(sm.step(&step1), StepOutcome::Continue(_)));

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
