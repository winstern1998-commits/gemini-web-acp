use gemini_web_acp::cdp::{CdpClient, CdpTarget};
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    resolve_idle_tab_ttl_secs, ModelChoice, SessionMode, DEFAULT_IDLE_TAB_TTL_SECS,
    GEMINI_APP_URL,
};
use gemini_web_acp::lock::FileLock;
use gemini_web_acp::session::{SessionRecord, SessionStore, TurnRecord};
use gemini_web_acp::tab_pool::{
    now_millis, plan_idle_tab_sweep, select_reusable_tab_for_session, ManagedTab, ManagedTabStore,
};
use gemini_web_acp::watch_deletes::{
    run_idle_tab_sweep_at, run_idle_tab_sweep_once, run_watch_deletes_loop_with_idle_sweep,
    IdleSweepSkipReason, WatchLoopConfig, DEFAULT_IDLE_TAB_SWEEP_SECS,
};
use gemini_web_acp::window_ctrl::{
    is_dedicated_chrome_visible, is_win32_window_considered_visible, save_window_state,
    SavedWindowRect, WindowState, WorkArea,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{mpsc, watch};

fn make_target(id: &str, url: &str) -> CdpTarget {
    CdpTarget {
        id: id.to_string(),
        target_type: "page".to_string(),
        title: "Gemini".to_string(),
        url: url.to_string(),
        web_socket_debugger_url: None,
    }
}

fn make_managed(target_id: &str, session_id: &str, url: &str, last_used_ms: u64, busy: bool) -> ManagedTab {
    ManagedTab {
        target_id: target_id.to_string(),
        session_id: session_id.to_string(),
        url: url.to_string(),
        last_used_ms,
        busy,
    }
}

struct MockCdpState {
    targets: Vec<CdpTarget>,
    requests: Vec<String>,
    fail_close_ids: HashSet<String>,
    fail_create_tab: bool,
    next_tab_seq: usize,
}

struct MockCdpServer {
    port: u16,
    state: Arc<Mutex<MockCdpState>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockCdpServer {
    fn start(initial_targets: Vec<CdpTarget>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock CDP port");
        let port = listener.local_addr().unwrap().port();
        listener
            .set_nonblocking(true)
            .expect("set nonblocking mock CDP listener");

        let state = Arc::new(Mutex::new(MockCdpState {
            targets: initial_targets,
            requests: Vec::new(),
            fail_close_ids: HashSet::new(),
            fail_create_tab: false,
            next_tab_seq: 1,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            continue;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let first_line = req.lines().next().unwrap_or("").to_string();

                        let (status, body) = {
                            let mut st = state_bg.lock().unwrap();
                            st.requests.push(first_line.clone());

                            if first_line.starts_with("GET /json/list ") {
                                let arr: Vec<serde_json::Value> = st
                                    .targets
                                    .iter()
                                    .map(|t| {
                                        json!({
                                            "id": t.id,
                                            "type": t.target_type,
                                            "title": t.title,
                                            "url": t.url,
                                        })
                                    })
                                    .collect();
                                ("200 OK", serde_json::to_string(&arr).unwrap())
                            } else if first_line.starts_with("GET /json/version ") {
                                (
                                    "200 OK",
                                    r#"{"Browser":"Chrome/159.0.0.0","webSocketDebuggerUrl":""}"#
                                        .to_string(),
                                )
                            } else if let Some(rest) = first_line.strip_prefix("PUT /json/new?") {
                                let url = rest.split_whitespace().next().unwrap_or(GEMINI_APP_URL);
                                if st.fail_create_tab {
                                    ("500 Internal Server Error", "create failed".to_string())
                                } else {
                                    let seq = st.next_tab_seq;
                                    st.next_tab_seq += 1;
                                    let new_id = format!("tab-keepalive-{}", seq);
                                    st.targets.push(make_target(&new_id, url));
                                    (
                                        "200 OK",
                                        json!({
                                            "id": new_id,
                                            "type": "page",
                                            "url": url
                                        })
                                        .to_string(),
                                    )
                                }
                            } else if let Some(rest) = first_line.strip_prefix("GET /json/close/") {
                                let tid = rest.split_whitespace().next().unwrap_or("");
                                if st.fail_close_ids.contains(tid) {
                                    ("500 Internal Server Error", "close failed".to_string())
                                } else if let Some(pos) =
                                    st.targets.iter().position(|t| t.id == tid)
                                {
                                    st.targets.remove(pos);
                                    ("200 OK", "Target is closing".to_string())
                                } else {
                                    ("404 Not Found", "No such target".to_string())
                                }
                            } else {
                                ("404 Not Found", "not found".to_string())
                            }
                        };

                        let resp = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            status,
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn live_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    fn live_targets(&self) -> Vec<CdpTarget> {
        self.state.lock().unwrap().targets.clone()
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl Drop for MockCdpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn idle_tab_ttl_config_env_cli_precedence_and_flags() {
    assert_eq!(DEFAULT_IDLE_TAB_TTL_SECS, 300);
    assert_eq!(DEFAULT_IDLE_TAB_SWEEP_SECS, 60);

    let dir = tempdir().unwrap();

    // 4. Default = 300s
    assert_eq!(resolve_idle_tab_ttl_secs(None, None, dir.path()), 300);

    // 3. config.json override (including 0 to disable)
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "idle_tab_ttl_secs": 420 }"#,
    )
    .unwrap();
    assert_eq!(resolve_idle_tab_ttl_secs(None, None, dir.path()), 420);

    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "idle_tab_ttl_secs": 0 }"#,
    )
    .unwrap();
    assert_eq!(resolve_idle_tab_ttl_secs(None, None, dir.path()), 0);

    // 2. Env override beats config.json (both non-zero and 0)
    assert_eq!(resolve_idle_tab_ttl_secs(None, Some(180), dir.path()), 180);
    std::fs::write(
        dir.path().join("config.json"),
        r#"{ "idle_tab_ttl_secs": 420 }"#,
    )
    .unwrap();
    assert_eq!(resolve_idle_tab_ttl_secs(None, Some(0), dir.path()), 0);

    // 1. CLI override beats env and config.json (both non-zero and 0)
    assert_eq!(
        resolve_idle_tab_ttl_secs(Some(90), Some(180), dir.path()),
        90
    );
    assert_eq!(
        resolve_idle_tab_ttl_secs(Some(0), Some(180), dir.path()),
        0
    );

    // CLI parsing for watch-deletes flags (--flag val and --flag=val)
    let cmd = parse_args([
        "gemini-web-acp",
        "watch-deletes",
        "--data-dir",
        &dir.path().to_string_lossy(),
        "--idle-tab-ttl-secs",
        "120",
        "--idle-tab-sweep-secs",
        "5",
    ])
    .expect("parse watch-deletes with idle tab flags");
    match cmd {
        Command::WatchDeletes(a) => {
            assert_eq!(a.idle_tab_ttl_secs, 120);
            assert_eq!(a.idle_tab_sweep_secs, 5);
        }
        other => panic!("expected WatchDeletes, got {:?}", other),
    }

    let cmd_eq = parse_args([
        "gemini-web-acp",
        "watch-deletes",
        "--data-dir",
        &dir.path().to_string_lossy(),
        "--idle-tab-ttl-secs=0",
        "--idle-tab-sweep-secs=10",
    ])
    .expect("parse watch-deletes =val");
    match cmd_eq {
        Command::WatchDeletes(a) => {
            assert_eq!(a.idle_tab_ttl_secs, 0);
            assert_eq!(a.idle_tab_sweep_secs, 10);
        }
        other => panic!("expected WatchDeletes, got {:?}", other),
    }
}

#[test]
fn plan_idle_tab_sweep_enforces_ttl_busy_unmanaged_and_keepalive_rules() {
    let now = 1_000_000u64;
    let ttl_secs = 300u64; // 300_000 ms
    let mut unmanaged = HashMap::new();

    let targets = vec![
        make_target("t-bare-1", "https://gemini.google.com/app"),
        make_target("t-bare-2", "https://gemini.google.com/app"),
        make_target("t-busy-old", "https://gemini.google.com/app/chat_busy"),
        make_target("t-idle-old", "https://gemini.google.com/app/chat_old"),
        make_target("t-idle-fresh", "https://gemini.google.com/app/chat_fresh"),
        make_target("t-unmanaged", "https://gemini.google.com/app/chat_manual"),
        make_target("t-usage", "https://gemini.google.com/usage"),
        make_target("t-other", "https://accounts.google.com/signin"),
    ];
    let managed = vec![
        make_managed("t-busy-old", "s-busy", "https://gemini.google.com/app/chat_busy", now - 900_000, true),
        make_managed("t-idle-old", "s-old", "https://gemini.google.com/app/chat_old", now - 301_000, false),
        make_managed("t-idle-fresh", "s-fresh", "https://gemini.google.com/app/chat_fresh", now - 60_000, false),
    ];

    // Disabled when ttl == 0
    let disabled = plan_idle_tab_sweep(&targets, &managed, &mut unmanaged, now, 0);
    assert!(disabled.tabs_to_close.is_empty());
    assert!(!disabled.need_keepalive_bare_tab);

    // First sweep: t-idle-old and excess t-bare-2 close; t-busy-old, t-idle-fresh, t-usage, t-other,
    // and newly-observed t-unmanaged stay open!
    let plan1 = plan_idle_tab_sweep(&targets, &managed, &mut unmanaged, now, ttl_secs);
    assert!(!plan1.need_keepalive_bare_tab);
    assert_eq!(plan1.tabs_to_close, vec!["t-idle-old", "t-bare-2"]);
    assert_eq!(unmanaged.get("t-unmanaged").copied(), Some(now));

    // Second sweep 299s later: t-unmanaged STILL not expired
    let plan2 = plan_idle_tab_sweep(&targets, &managed, &mut unmanaged, now + 299_000, ttl_secs);
    assert!(!plan2.tabs_to_close.contains(&"t-unmanaged".to_string()));

    // Third sweep 300s later: t-unmanaged NOW expires!
    let plan3 = plan_idle_tab_sweep(&targets, &managed, &mut unmanaged, now + 300_000, ttl_secs);
    assert!(plan3.tabs_to_close.contains(&"t-unmanaged".to_string()));
    assert!(!plan3.tabs_to_close.contains(&"t-busy-old".to_string()));
    assert!(!plan3.tabs_to_close.contains(&"t-usage".to_string()));
    assert!(!plan3.tabs_to_close.contains(&"t-other".to_string()));

    // All-expired conversation tabs with 0 bare /app tabs -> need_keepalive_bare_tab = true
    let all_expired_targets = vec![
        make_target("t-exp-a", "https://gemini.google.com/app/chat_a"),
        make_target("t-exp-b", "https://gemini.google.com/app/chat_b"),
    ];
    let all_expired_managed = vec![
        make_managed("t-exp-a", "s-a", "https://gemini.google.com/app/chat_a", now - 400_000, false),
        make_managed("t-exp-b", "s-b", "https://gemini.google.com/app/chat_b", now - 350_000, false),
    ];
    let mut unmanaged2 = HashMap::new();
    let keepalive_plan =
        plan_idle_tab_sweep(&all_expired_targets, &all_expired_managed, &mut unmanaged2, now, ttl_secs);
    assert!(keepalive_plan.need_keepalive_bare_tab);
    assert_eq!(keepalive_plan.tabs_to_close, vec!["t-exp-a", "t-exp-b"]);
}

#[test]
fn turn_finish_set_busy_false_refreshes_last_used_ms_for_full_post_turn_ttl() {
    let dir = tempdir().unwrap();
    let store = ManagedTabStore::new(dir.path());

    // Seed an older managed-tabs.json entry simulating a 3-minute-long busy generation.
    let started_ms = now_millis().saturating_sub(240_000);
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [{
                "target_id": "t-long-turn",
                "session_id": "s-long",
                "url": "https://gemini.google.com/app/chat_long",
                "last_used_ms": started_ms,
                "busy": true
            }]
        })
        .to_string(),
    )
    .unwrap();

    // While busy=true, even after 400s elapsed since start, it must NOT be scheduled for closure.
    let targets = vec![
        make_target("t-bare", GEMINI_APP_URL),
        make_target("t-long-turn", "https://gemini.google.com/app/chat_long"),
    ];
    let mut unmanaged = HashMap::new();
    let plan_while_busy =
        plan_idle_tab_sweep(&targets, &store.list(), &mut unmanaged, started_ms + 400_000, 300);
    assert!(plan_while_busy.tabs_to_close.is_empty());

    // Turn finishes: BusyTabGuard::drop calls set_busy(false, final_url), refreshing last_used_ms!
    store
        .set_busy(
            "t-long-turn",
            false,
            Some("https://gemini.google.com/app/chat_long"),
        )
        .unwrap();
    let after = store.list();
    let tab = after.iter().find(|t| t.target_id == "t-long-turn").unwrap();
    assert!(!tab.busy);
    assert!(
        tab.last_used_ms > started_ms + 100_000,
        "set_busy(false) must refresh last_used_ms to turn completion time"
    );

    // Immediately after turn completion (e.g. +10s), tab gets a full 300s idle TTL and stays open!
    let plan_right_after =
        plan_idle_tab_sweep(&targets, &after, &mut unmanaged, tab.last_used_ms + 10_000, 300);
    assert!(plan_right_after.tabs_to_close.is_empty());

    // Only once 300s elapse AFTER turn completion does it expire.
    let plan_after_ttl =
        plan_idle_tab_sweep(&targets, &after, &mut unmanaged, tab.last_used_ms + 300_000, 300);
    assert_eq!(plan_after_ttl.tabs_to_close, vec!["t-long-turn"]);
}

#[test]
fn chrome_visibility_guards_handle_window_state_and_win32_styles() {
    let screen = WorkArea {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    let on_screen = SavedWindowRect {
        x: 100,
        y: 100,
        width: 1200,
        height: 800,
    };
    let off_screen = SavedWindowRect {
        x: 2200,
        y: 0,
        width: 1200,
        height: 800,
    };
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;

    // Normal visible window on-screen -> visible (pause idle sweep)
    assert!(is_win32_window_considered_visible(
        true, 0, false, on_screen, screen
    ));
    // Hidden via hide-chrome (WS_EX_TOOLWINDOW + off-screen) -> NOT visible
    assert!(!is_win32_window_considered_visible(
        true,
        WS_EX_TOOLWINDOW,
        false,
        off_screen,
        screen
    ));
    // WS_EX_TOOLWINDOW even on-screen -> NOT visible
    assert!(!is_win32_window_considered_visible(
        true,
        WS_EX_TOOLWINDOW,
        false,
        on_screen,
        screen
    ));
    // Minimized / iconic -> NOT visible
    assert!(!is_win32_window_considered_visible(
        true, 0, true, on_screen, screen
    ));
    // Not visible -> NOT visible
    assert!(!is_win32_window_considered_visible(
        false, 0, false, on_screen, screen
    ));

    // window-state.json checks (isolated ephemeral port & temp dir never matches live Chrome 9223)
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: on_screen,
            hidden: false,
        },
    )
    .unwrap();
    assert!(is_dedicated_chrome_visible("http://127.0.0.1:59991", dir.path()));

    save_window_state(
        dir.path(),
        &WindowState {
            rect: on_screen,
            hidden: true,
        },
    )
    .unwrap();
    assert!(!is_dedicated_chrome_visible("http://127.0.0.1:59991", dir.path()));
}

#[tokio::test]
async fn idle_sweep_closes_expired_tabs_preserves_busy_and_sessions_and_recovers_seamlessly() {
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();

    // Persist session in sessions.json for chat_expired
    let session_store = SessionStore::new(dir.path()).unwrap();
    session_store
        .save(&SessionRecord {
            session_id: "sess-expired-1".to_string(),
            cwd: r"C:\Workspaces\demo".to_string(),
            model: ModelChoice::Neon,
            session_mode: SessionMode::Task,
            conversation_url: Some("https://gemini.google.com/app/chat_expired".to_string()),
            orca_session_id: Some("orca-sess-expired-1".to_string()),
            orca_confirmed_present: true,
            context_injected: true,
            context_deferred: false,
            history: vec![TurnRecord {
                user: "Remember this".to_string(),
                thoughts: vec![],
                assistant: "Saved!".to_string(),
                timestamp_secs: 1000,
            }],
            created_at_secs: 900,
            updated_at_secs: 1000,
        })
        .unwrap();

    let server = MockCdpServer::start(vec![
        make_target("tab-bare", GEMINI_APP_URL),
        make_target("tab-expired", "https://gemini.google.com/app/chat_expired"),
        make_target("tab-busy", "https://gemini.google.com/app/chat_busy"),
        make_target("tab-fresh", "https://gemini.google.com/app/chat_fresh"),
    ]);

    let now = 2_000_000u64;
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [
                {
                    "target_id": "tab-expired",
                    "session_id": "sess-expired-1",
                    "url": "https://gemini.google.com/app/chat_expired",
                    "last_used_ms": now - 350_000,
                    "busy": false
                },
                {
                    "target_id": "tab-busy",
                    "session_id": "sess-busy-1",
                    "url": "https://gemini.google.com/app/chat_busy",
                    "last_used_ms": now - 900_000,
                    "busy": true
                },
                {
                    "target_id": "tab-fresh",
                    "session_id": "sess-fresh-1",
                    "url": "https://gemini.google.com/app/chat_fresh",
                    "last_used_ms": now - 30_000,
                    "busy": false
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let cdp = CdpClient::new(server.url());
    let mut unmanaged = HashMap::new();
    let report = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;

    assert_eq!(report.skipped, None);
    assert!(!report.keepalive_created);
    assert_eq!(report.closed_target_ids, vec!["tab-expired"]);
    assert!(report.failed_target_ids.is_empty());

    // Live tabs: tab-expired closed; tab-bare, tab-busy, tab-fresh intact
    assert_eq!(server.live_ids(), vec!["tab-bare", "tab-busy", "tab-fresh"]);

    // managed-tabs.json removed tab-expired, kept tab-busy & tab-fresh
    let tab_store = ManagedTabStore::new(dir.path());
    let remaining_managed = tab_store.list();
    assert!(!remaining_managed.iter().any(|t| t.target_id == "tab-expired"));
    assert!(remaining_managed.iter().any(|t| t.target_id == "tab-busy" && t.busy));
    assert!(remaining_managed.iter().any(|t| t.target_id == "tab-fresh" && !t.busy));

    // sessions.json remains 100% intact!
    let rec = session_store.load("sess-expired-1").unwrap().unwrap();
    assert_eq!(
        rec.conversation_url.as_deref(),
        Some("https://gemini.google.com/app/chat_expired")
    );
    assert_eq!(rec.orca_session_id.as_deref(), Some("orca-sess-expired-1"));
    assert_eq!(rec.history.len(), 1);

    // Seamless recovery: next ensure_session_tab reuses the 1 keep-alive bare /app tab and navigates!
    let recovery_plan = select_reusable_tab_for_session(
        &server.live_targets(),
        &remaining_managed,
        "sess-expired-1",
        Some("tab-expired"),
        rec.conversation_url.as_deref().unwrap(),
    );
    assert_eq!(recovery_plan.reuse_target_id.as_deref(), Some("tab-bare"));
    assert!(recovery_plan.needs_navigate);
}

#[tokio::test]
async fn idle_sweep_pauses_when_chrome_visible_and_resumes_when_hidden() {
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: false,
        },
    )
    .unwrap();

    let server = MockCdpServer::start(vec![
        make_target("tab-bare", GEMINI_APP_URL),
        make_target("tab-expired", "https://gemini.google.com/app/chat_exp"),
    ]);
    let now = 2_000_000u64;
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [{
                "target_id": "tab-expired",
                "session_id": "sess-1",
                "url": "https://gemini.google.com/app/chat_exp",
                "last_used_ms": now - 600_000,
                "busy": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    let cdp = CdpClient::new(server.url());
    let mut unmanaged = HashMap::new();
    unmanaged.insert("tab-manual-old".to_string(), now - 900_000);

    // While hidden == false, sweep pauses completely with zero CDP calls and clears unmanaged clock
    let paused = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;
    assert_eq!(paused.skipped, Some(IdleSweepSkipReason::ChromeVisible));
    assert!(paused.closed_target_ids.is_empty());
    assert!(server.requests().is_empty());
    assert!(unmanaged.is_empty());
    assert_eq!(server.live_ids().len(), 2);

    // User clicks hide-chrome -> hidden == true -> next sweep resumes and closes tab-expired
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();
    let resumed = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;
    assert_eq!(resumed.skipped, None);
    assert_eq!(resumed.closed_target_ids, vec!["tab-expired"]);
    assert_eq!(server.live_ids(), vec!["tab-bare"]);
}

#[tokio::test]
async fn idle_sweep_enforces_keepalive_invariant_when_all_tabs_are_expired() {
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();

    // ALL live tabs are expired conversation tabs (NO bare /app tab open!)
    let server = MockCdpServer::start(vec![
        make_target("tab-exp-1", "https://gemini.google.com/app/chat_1"),
        make_target("tab-exp-2", "https://gemini.google.com/app/chat_2"),
    ]);
    let now = 3_000_000u64;
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [
                {
                    "target_id": "tab-exp-1",
                    "session_id": "s1",
                    "url": "https://gemini.google.com/app/chat_1",
                    "last_used_ms": now - 500_000,
                    "busy": false
                },
                {
                    "target_id": "tab-exp-2",
                    "session_id": "s2",
                    "url": "https://gemini.google.com/app/chat_2",
                    "last_used_ms": now - 400_000,
                    "busy": false
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let cdp = CdpClient::new(server.url());
    let mut unmanaged = HashMap::new();
    let report = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;

    assert_eq!(report.skipped, None);
    assert!(report.keepalive_created);
    assert_eq!(report.closed_target_ids, vec!["tab-exp-1", "tab-exp-2"]);

    // Exactly 1 bare /app keep-alive tab remains (NEVER 0!)
    let live = server.live_targets();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, "tab-keepalive-1");
    assert_eq!(live[0].url, GEMINI_APP_URL);

    // Verify strict operation order: PUT /json/new MUST happen BEFORE any GET /json/close/!
    let reqs = server.requests();
    let create_idx = reqs
        .iter()
        .position(|r| r.starts_with("PUT /json/new?"))
        .expect("keepalive tab must be created via PUT /json/new");
    let first_close_idx = reqs
        .iter()
        .position(|r| r.starts_with("GET /json/close/"))
        .expect("expired tabs must be closed");
    assert!(
        create_idx < first_close_idx,
        "keep-alive bare /app tab MUST be created and verified BEFORE closing expired tabs; requests={:?}",
        reqs
    );

    // Even if keep-alive creation fails, remaining_page_count <= 1 guard NEVER exits Chrome!
    let server_fail = MockCdpServer::start(vec![
        make_target("tab-fail-1", "https://gemini.google.com/app/chat_f1"),
        make_target("tab-fail-2", "https://gemini.google.com/app/chat_f2"),
    ]);
    server_fail.state.lock().unwrap().fail_create_tab = true;
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [
                {
                    "target_id": "tab-fail-1",
                    "session_id": "sf1",
                    "url": "https://gemini.google.com/app/chat_f1",
                    "last_used_ms": now - 500_000,
                    "busy": false
                },
                {
                    "target_id": "tab-fail-2",
                    "session_id": "sf2",
                    "url": "https://gemini.google.com/app/chat_f2",
                    "last_used_ms": now - 400_000,
                    "busy": false
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let cdp_fail = CdpClient::new(server_fail.url());
    let fail_report = run_idle_tab_sweep_at(&cdp_fail, dir.path(), 300, now, &mut unmanaged).await;
    assert!(!fail_report.keepalive_created);
    assert_eq!(fail_report.closed_target_ids, vec!["tab-fail-1"]);
    assert_eq!(
        server_fail.live_ids(),
        vec!["tab-fail-2"],
        "must stop at 1 remaining page tab when keepalive creation fails"
    );
}

#[tokio::test]
async fn idle_sweep_removes_only_succeeded_closes_and_handles_disabled_and_fail_open() {
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();

    let server = MockCdpServer::start(vec![
        make_target("tab-bare", GEMINI_APP_URL),
        make_target("tab-fail", "https://gemini.google.com/app/chat_fail"),
        make_target("tab-ok", "https://gemini.google.com/app/chat_ok"),
    ]);
    server
        .state
        .lock()
        .unwrap()
        .fail_close_ids
        .insert("tab-fail".to_string());

    let now = 4_000_000u64;
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [
                {
                    "target_id": "tab-fail",
                    "session_id": "s-fail",
                    "url": "https://gemini.google.com/app/chat_fail",
                    "last_used_ms": now - 500_000,
                    "busy": false
                },
                {
                    "target_id": "tab-ok",
                    "session_id": "s-ok",
                    "url": "https://gemini.google.com/app/chat_ok",
                    "last_used_ms": now - 450_000,
                    "busy": false
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let cdp = CdpClient::new(server.url());
    let mut unmanaged = HashMap::new();

    // ttl = 0 disables completely (zero CDP requests)
    let disabled = run_idle_tab_sweep_at(&cdp, dir.path(), 0, now, &mut unmanaged).await;
    assert_eq!(disabled.skipped, Some(IdleSweepSkipReason::Disabled));
    assert!(server.requests().is_empty());

    // Holding cdp-setup.lock causes non-blocking skip
    {
        let _setup_lock = FileLock::try_acquire(dir.path().join("cdp-setup.lock"))
            .unwrap()
            .unwrap();
        let locked = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;
        assert_eq!(locked.skipped, Some(IdleSweepSkipReason::SetupLockBusy));
        assert!(server.requests().is_empty());
    }

    // Partial close failure: ONLY tab-ok is removed from managed-tabs.json; tab-fail stays!
    let report = run_idle_tab_sweep_at(&cdp, dir.path(), 300, now, &mut unmanaged).await;
    assert_eq!(report.closed_target_ids, vec!["tab-ok"]);
    assert_eq!(report.failed_target_ids, vec!["tab-fail"]);
    let managed_after = ManagedTabStore::new(dir.path()).list();
    assert!(managed_after.iter().any(|t| t.target_id == "tab-fail"));
    assert!(!managed_after.iter().any(|t| t.target_id == "tab-ok"));

    // Unreachable CDP fails open silently
    let bad_cdp = CdpClient::new("http://127.0.0.1:1");
    let offline = run_idle_tab_sweep_at(&bad_cdp, dir.path(), 300, now, &mut unmanaged).await;
    assert_eq!(offline.skipped, Some(IdleSweepSkipReason::CdpUnreachable));
}

#[tokio::test]
async fn watch_deletes_loop_runs_periodic_idle_tab_sweep_independently() {
    let dir = tempdir().unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();

    let server = MockCdpServer::start(vec![make_target(
        "tab-exp-loop",
        "https://gemini.google.com/app/chat_loop",
    )]);
    let old_ms = now_millis().saturating_sub(600_000);
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [{
                "target_id": "tab-exp-loop",
                "session_id": "s-loop",
                "url": "https://gemini.google.com/app/chat_loop",
                "last_used_ms": old_ms,
                "busy": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    let (_fs_tx, fs_rx) = mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = watch::channel(false);
    let sweep_ticks = Arc::new(AtomicUsize::new(0));
    let sweep_ticks_bg = Arc::clone(&sweep_ticks);
    let cdp = CdpClient::new(server.url());
    let data_dir = dir.path().to_path_buf();
    let unmanaged = Arc::new(tokio::sync::Mutex::new(HashMap::<String, u64>::new()));

    let task = tokio::spawn(async move {
        run_watch_deletes_loop_with_idle_sweep(
            WatchLoopConfig {
                debounce: Duration::from_millis(500),
                fallback_interval: None,
                run_initial_pass: false,
            },
            Some(Duration::from_millis(80)),
            fs_rx,
            stop_rx,
            || async { Err("unused".to_string()) },
            move || {
                let cdp_c = cdp.clone();
                let dd = data_dir.clone();
                let ticks = Arc::clone(&sweep_ticks_bg);
                let tracker = Arc::clone(&unmanaged);
                async move {
                    ticks.fetch_add(1, Ordering::SeqCst);
                    let mut map = tracker.lock().await;
                    let _ = run_idle_tab_sweep_once(&cdp_c, &dd, 300, &mut map).await;
                }
            },
        )
        .await;
    });

    // Wait for at least 1 periodic idle sweep tick
    for _ in 0..30 {
        if sweep_ticks.load(Ordering::SeqCst) >= 1 && server.live_ids() == vec!["tab-keepalive-1"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    assert!(sweep_ticks.load(Ordering::SeqCst) >= 1);
    assert_eq!(server.live_ids(), vec!["tab-keepalive-1"]);

    let _ = stop_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("loop shuts down promptly")
        .unwrap();
}

struct ChildKillGuard(Option<std::process::Child>);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn cli_watch_deletes_binary_sweeps_idle_tabs_and_honors_env_var_zero() {
    let bin = env!("CARGO_BIN_EXE_gemini-web-acp");

    // 1. Help output documents --idle-tab-ttl-secs and --idle-tab-sweep-secs
    let help = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args(["watch-deletes", "--help"])
        .output()
        .expect("run watch-deletes --help");
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--idle-tab-ttl-secs"));
    assert!(help_out.contains("--idle-tab-sweep-secs"));

    // 2. Real binary watch-deletes with --idle-tab-ttl-secs 1 --idle-tab-sweep-secs 1
    //    sweeps an expired tab and creates a bare /app keep-alive tab on an isolated mock CDP server.
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("agent-session-domain.db");
    std::fs::write(&db_path, b"placeholder").unwrap();
    save_window_state(
        dir.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();

    let server = MockCdpServer::start(vec![make_target(
        "tab-bin-exp",
        "https://gemini.google.com/app/chat_bin_exp",
    )]);
    let old_ms = now_millis().saturating_sub(60_000);
    std::fs::write(
        dir.path().join("managed-tabs.json"),
        json!({
            "tabs": [{
                "target_id": "tab-bin-exp",
                "session_id": "s-bin",
                "url": "https://gemini.google.com/app/chat_bin_exp",
                "last_used_ms": old_ms,
                "busy": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    let child = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .env_remove("GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS")
        .args([
            "watch-deletes",
            "--cdp-url",
            &server.url(),
            "--data-dir",
            &dir.path().to_string_lossy(),
            "--orca-db",
            &db_path.to_string_lossy(),
            "--fallback-interval-secs",
            "0",
            "--idle-tab-ttl-secs",
            "1",
            "--idle-tab-sweep-secs",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn watch-deletes binary");
    let _guard = ChildKillGuard(Some(child));

    let mut swept = false;
    for _ in 0..60 {
        if server.live_ids() == vec!["tab-keepalive-1"] {
            swept = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        swept,
        "watch-deletes binary should sweep expired tab and leave 1 bare keep-alive tab; live={:?}, reqs={:?}",
        server.live_ids(),
        server.requests()
    );
    drop(_guard);

    // 3. Env var GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS=0 disables sweeping completely in the real binary.
    let dir2 = tempdir().unwrap();
    let db_path2 = dir2.path().join("agent-session-domain.db");
    std::fs::write(&db_path2, b"placeholder").unwrap();
    save_window_state(
        dir2.path(),
        &WindowState {
            rect: SavedWindowRect::default(),
            hidden: true,
        },
    )
    .unwrap();
    let server2 = MockCdpServer::start(vec![make_target(
        "tab-bin-stay",
        "https://gemini.google.com/app/chat_bin_stay",
    )]);
    std::fs::write(
        dir2.path().join("managed-tabs.json"),
        json!({
            "tabs": [{
                "target_id": "tab-bin-stay",
                "session_id": "s-stay",
                "url": "https://gemini.google.com/app/chat_bin_stay",
                "last_used_ms": old_ms,
                "busy": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    let child2 = StdCommand::new(bin)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .env("GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS", "0")
        .args([
            "watch-deletes",
            "--cdp-url",
            &server2.url(),
            "--data-dir",
            &dir2.path().to_string_lossy(),
            "--orca-db",
            &db_path2.to_string_lossy(),
            "--fallback-interval-secs",
            "0",
            "--idle-tab-sweep-secs",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn watch-deletes binary with TTL=0");
    let _guard2 = ChildKillGuard(Some(child2));

    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(
        server2.live_ids(),
        vec!["tab-bin-stay"],
        "GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS=0 must disable idle tab sweeping completely"
    );
    assert!(
        server2.requests().is_empty(),
        "disabled idle sweep should not touch CDP; reqs={:?}",
        server2.requests()
    );
}

