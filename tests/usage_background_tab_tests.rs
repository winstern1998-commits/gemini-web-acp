use futures_util::{SinkExt, StreamExt};
use gemini_web_acp::cdp::{CdpClient, CdpTarget};
use gemini_web_acp::cli::UsageArgs;
use gemini_web_acp::usage::{
    load_cached_usage, run_usage, save_cached_usage, UsageMetric, UsageSnapshot, GEMINI_USAGE_URL,
};
use serde_json::{json, Value};
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

#[derive(Debug, Clone)]
struct RecordedWsCall {
    path: String,
    method: String,
    params: Value,
}

#[derive(Debug, Clone)]
struct MockPageResponse {
    url: String,
    ready_state: String,
    body_text: String,
}

impl Default for MockPageResponse {
    fn default() -> Self {
        Self {
            url: GEMINI_USAGE_URL.to_string(),
            ready_state: "complete".to_string(),
            body_text: concat!(
                "Usage limits\n",
                "PRO\n",
                "Current usage\n",
                "45% used\n",
                "Resets at 18:00\n",
                "Weekly limit\n",
                "12% used\n",
                "Resets on 30 Dec at 20:59\n",
                "Extra usage\n",
                "Off\n"
            )
            .to_string(),
        }
    }
}

#[derive(Default)]
struct MockCdpConfig {
    omit_ws_debugger_url: bool,
    reject_background_param: bool,
    reject_all_create_target: bool,
    omit_created_target_from_list: bool,
    fail_http_close: bool,
    fail_page_ws: bool,
    page_response: MockPageResponse,
}

struct MockCdpState {
    config: MockCdpConfig,
    targets: Vec<CdpTarget>,
    http_requests: Vec<String>,
    ws_calls: Vec<RecordedWsCall>,
    closed_target_ids: Vec<String>,
    next_seq: usize,
}

struct MockCdpHarness {
    http_port: u16,
    ws_port: u16,
    state: Arc<Mutex<MockCdpState>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl MockCdpHarness {
    async fn start(initial_targets: Vec<CdpTarget>, config: MockCdpConfig) -> Self {
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();

        let state = Arc::new(Mutex::new(MockCdpState {
            config,
            targets: initial_targets,
            http_requests: Vec::new(),
            ws_calls: Vec::new(),
            closed_target_ids: Vec::new(),
            next_seq: 1,
        }));

        // HTTP CDP endpoint (/json/version, /json/list, /json/new, /json/close, /json/activate)
        let http_state = Arc::clone(&state);
        let http_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = http_listener.accept().await else {
                    break;
                };
                let st_arc = Arc::clone(&http_state);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("").to_string();

                    let (status, body) = {
                        let mut st = st_arc.lock().unwrap();
                        st.http_requests.push(first_line.clone());

                        if first_line.starts_with("GET /json/version ") {
                            let ws_url = if st.config.omit_ws_debugger_url {
                                String::new()
                            } else {
                                format!("ws://127.0.0.1:{}/devtools/browser/mock", ws_port)
                            };
                            (
                                "200 OK",
                                json!({
                                    "Browser": "Chrome/159.0.0.0",
                                    "webSocketDebuggerUrl": ws_url
                                })
                                .to_string(),
                            )
                        } else if first_line.starts_with("GET /json/list ") {
                            let arr: Vec<Value> = st
                                .targets
                                .iter()
                                .map(|t| {
                                    json!({
                                        "id": t.id,
                                        "type": t.target_type,
                                        "title": t.title,
                                        "url": t.url,
                                        "webSocketDebuggerUrl": t.web_socket_debugger_url
                                    })
                                })
                                .collect();
                            ("200 OK", serde_json::to_string(&arr).unwrap())
                        } else if let Some(rest) = first_line.strip_prefix("PUT /json/new?") {
                            let url = rest.split_whitespace().next().unwrap_or("").to_string();
                            let seq = st.next_seq;
                            st.next_seq += 1;
                            let id = format!("http-tab-{}", seq);
                            let page_ws = format!("ws://127.0.0.1:{}/devtools/page/{}", ws_port, id);
                            if !st.config.omit_created_target_from_list {
                                st.targets.push(CdpTarget {
                                    id: id.clone(),
                                    target_type: "page".to_string(),
                                    title: "Fallback Tab".to_string(),
                                    url: url.clone(),
                                    web_socket_debugger_url: Some(page_ws.clone()),
                                });
                            }
                            (
                                "200 OK",
                                json!({
                                    "id": id,
                                    "type": "page",
                                    "url": url,
                                    "webSocketDebuggerUrl": page_ws
                                })
                                .to_string(),
                            )
                        } else if let Some(rest) = first_line.strip_prefix("GET /json/close/") {
                            let tid = rest.split_whitespace().next().unwrap_or("").to_string();
                            if st.config.fail_http_close {
                                ("500 Internal Server Error", "http close disabled".to_string())
                            } else {
                                st.targets.retain(|t| t.id != tid);
                                st.closed_target_ids.push(tid);
                                ("200 OK", "Target is closing".to_string())
                            }
                        } else if first_line.starts_with("GET /json/activate/") {
                            ("200 OK", "Target activated".to_string())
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
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        // WebSocket CDP endpoint (browser WS + page WS)
        let ws_state = Arc::clone(&state);
        let ws_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = ws_listener.accept().await else {
                    break;
                };
                let st_arc = Arc::clone(&ws_state);
                tokio::spawn(async move {
                    let captured_path = Arc::new(Mutex::new(String::new()));
                    let path_sink = Arc::clone(&captured_path);
                    let fail_page = st_arc.lock().unwrap().config.fail_page_ws;

                    let ws_res = accept_hdr_async(stream, move |req: &Request, resp: Response| {
                        let path = req.uri().path().to_string();
                        *path_sink.lock().unwrap() = path.clone();
                        if fail_page && path.starts_with("/devtools/page/") {
                            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                .status(503)
                                .body(Some("page ws unavailable".to_string()))
                                .unwrap());
                        }
                        Ok(resp)
                    })
                    .await;

                    let Ok(mut ws) = ws_res else {
                        return;
                    };
                    let path = captured_path.lock().unwrap().clone();

                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(raw) = msg else {
                            continue;
                        };
                        let Ok(req_val) = serde_json::from_str::<Value>(&raw) else {
                            continue;
                        };
                        let id = req_val.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                        let method = req_val
                            .get("method")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let params = req_val.get("params").cloned().unwrap_or(Value::Null);

                        let reply = {
                            let mut st = st_arc.lock().unwrap();
                            st.ws_calls.push(RecordedWsCall {
                                path: path.clone(),
                                method: method.clone(),
                                params: params.clone(),
                            });

                            match method.as_str() {
                                "Target.createTarget" => {
                                    let url = params
                                        .get("url")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let has_background = params.get("background").is_some();

                                    if st.config.reject_all_create_target
                                        || (st.config.reject_background_param && has_background)
                                    {
                                        json!({
                                            "id": id,
                                            "error": {
                                                "code": -32602,
                                                "message": "Target.createTarget rejected"
                                            }
                                        })
                                    } else {
                                        let seq = st.next_seq;
                                        st.next_seq += 1;
                                        let tid = if has_background {
                                            format!("bg-tab-{}", seq)
                                        } else {
                                            format!("fg-tab-{}", seq)
                                        };
                                        let page_ws = format!(
                                            "ws://127.0.0.1:{}/devtools/page/{}",
                                            ws_port, tid
                                        );
                                        if !st.config.omit_created_target_from_list {
                                            st.targets.push(CdpTarget {
                                                id: tid.clone(),
                                                target_type: "page".to_string(),
                                                title: "Usage".to_string(),
                                                url,
                                                web_socket_debugger_url: Some(page_ws),
                                            });
                                        }
                                        json!({
                                            "id": id,
                                            "result": { "targetId": tid }
                                        })
                                    }
                                }
                                "Target.closeTarget" => {
                                    let tid = params
                                        .get("targetId")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    st.targets.retain(|t| t.id != tid);
                                    st.closed_target_ids.push(tid);
                                    json!({ "id": id, "result": { "success": true } })
                                }
                                "Runtime.enable" | "Page.enable" | "Target.activateTarget"
                                | "Page.bringToFront" => {
                                    json!({ "id": id, "result": {} })
                                }
                                "Runtime.evaluate" => {
                                    let page = st.config.page_response.clone();
                                    json!({
                                        "id": id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "url": page.url,
                                                    "readyState": page.ready_state,
                                                    "bodyText": page.body_text
                                                }
                                            }
                                        }
                                    })
                                }
                                _ => json!({ "id": id, "result": {} }),
                            }
                        };

                        if ws.send(Message::Text(reply.to_string())).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        Self {
            http_port,
            ws_port,
            state,
            tasks: vec![http_task, ws_task],
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.http_port)
    }

    fn http_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().http_requests.clone()
    }

    fn ws_calls(&self) -> Vec<RecordedWsCall> {
        self.state.lock().unwrap().ws_calls.clone()
    }

    fn live_target_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .targets
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    fn closed_target_ids(&self) -> Vec<String> {
        self.state.lock().unwrap().closed_target_ids.clone()
    }

    fn assert_no_activation_calls(&self) {
        let http = self.http_requests();
        assert!(
            !http.iter().any(|r| r.contains("/json/activate/")),
            "unexpected HTTP /json/activate call: {:?}",
            http
        );
        let ws = self.ws_calls();
        assert!(
            !ws.iter().any(|c| c.method == "Target.activateTarget" || c.method == "Page.bringToFront"),
            "unexpected activation/foreground CDP call: {:?}",
            ws
        );
    }
}

impl Drop for MockCdpHarness {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn active_user_tab() -> CdpTarget {
    CdpTarget {
        id: "user-active-tab".to_string(),
        target_type: "page".to_string(),
        title: "Active Gemini Chat".to_string(),
        url: "https://gemini.google.com/app/abc123".to_string(),
        web_socket_debugger_url: None,
    }
}

#[tokio::test]
async fn create_background_tab_uses_browser_ws_target_create_target_with_background_true() {
    let harness = MockCdpHarness::start(vec![active_user_tab()], MockCdpConfig::default()).await;
    let client = CdpClient::new(harness.base_url());

    let target = client
        .create_background_tab(GEMINI_USAGE_URL)
        .await
        .expect("create_background_tab should succeed");

    assert_eq!(target.id, "bg-tab-1");
    assert_eq!(target.url, GEMINI_USAGE_URL);
    assert_eq!(
        target.web_socket_debugger_url.as_deref(),
        Some(format!("ws://127.0.0.1:{}/devtools/page/bg-tab-1", harness.ws_port).as_str())
    );

    let http = harness.http_requests();
    assert!(http.iter().any(|r| r.starts_with("GET /json/version ")));
    assert!(http.iter().any(|r| r.starts_with("GET /json/list ")));
    assert!(
        !http.iter().any(|r| r.starts_with("PUT /json/new?")),
        "must NOT fall back to PUT /json/new when browser WS succeeds: {:?}",
        http
    );

    let ws = harness.ws_calls();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].path, "/devtools/browser/mock");
    assert_eq!(ws[0].method, "Target.createTarget");
    assert_eq!(
        ws[0].params,
        json!({ "url": GEMINI_USAGE_URL, "background": true })
    );

    harness.assert_no_activation_calls();
}

#[tokio::test]
async fn create_background_tab_constructs_page_ws_url_when_target_not_yet_in_json_list() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            omit_created_target_from_list: true,
            ..Default::default()
        },
    )
    .await;
    let client = CdpClient::new(harness.base_url());

    let target = client
        .create_background_tab(GEMINI_USAGE_URL)
        .await
        .expect("should construct CdpTarget when /json/list omits new target");

    assert_eq!(target.id, "bg-tab-1");
    assert_eq!(target.target_type, "page");
    assert_eq!(target.url, GEMINI_USAGE_URL);
    assert_eq!(
        target.web_socket_debugger_url.as_deref(),
        Some(format!("ws://127.0.0.1:{}/devtools/page/bg-tab-1", harness.http_port).as_str())
    );
    harness.assert_no_activation_calls();
}

#[tokio::test]
async fn create_background_tab_falls_back_when_version_lacks_ws_debugger_url() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            omit_ws_debugger_url: true,
            ..Default::default()
        },
    )
    .await;
    let client = CdpClient::new(harness.base_url());

    let target = client
        .create_background_tab(GEMINI_USAGE_URL)
        .await
        .expect("should fall back cleanly to HTTP /json/new when webSocketDebuggerUrl is empty");

    assert_eq!(target.id, "http-tab-1");
    assert_eq!(target.url, GEMINI_USAGE_URL);

    let http = harness.http_requests();
    assert!(http.iter().any(|r| r.starts_with("GET /json/version ")));
    assert!(http.iter().any(|r| r.starts_with("PUT /json/new?")));
    assert!(harness.ws_calls().is_empty());
    harness.assert_no_activation_calls();
}

#[tokio::test]
async fn create_background_tab_falls_back_to_create_tab_when_background_param_rejected() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            reject_background_param: true,
            ..Default::default()
        },
    )
    .await;
    let client = CdpClient::new(harness.base_url());

    let target = client
        .create_background_tab(GEMINI_USAGE_URL)
        .await
        .expect("should fall back to create_tab(url) when background:true is rejected");

    assert_eq!(target.id, "fg-tab-1");
    let ws = harness.ws_calls();
    assert_eq!(ws.len(), 2);
    assert_eq!(ws[0].method, "Target.createTarget");
    assert_eq!(
        ws[0].params,
        json!({ "url": GEMINI_USAGE_URL, "background": true })
    );
    assert_eq!(ws[1].method, "Target.createTarget");
    assert_eq!(ws[1].params, json!({ "url": GEMINI_USAGE_URL }));
    harness.assert_no_activation_calls();
}

#[tokio::test]
async fn create_background_tab_falls_back_to_http_when_all_ws_create_target_calls_fail() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            reject_all_create_target: true,
            ..Default::default()
        },
    )
    .await;
    let client = CdpClient::new(harness.base_url());

    let target = client
        .create_background_tab(GEMINI_USAGE_URL)
        .await
        .expect("should fall back to PUT /json/new when all Target.createTarget calls fail");

    assert_eq!(target.id, "http-tab-1");
    assert!(harness
        .http_requests()
        .iter()
        .any(|r| r.starts_with("PUT /json/new?")));
    harness.assert_no_activation_calls();
}

#[tokio::test]
async fn usage_run_opens_background_tab_reads_dom_never_activates_and_closes_tab_on_success() {
    let harness = MockCdpHarness::start(vec![active_user_tab()], MockCdpConfig::default()).await;
    let tmp = TempDir::new().unwrap();

    let args = UsageArgs {
        cdp_url: harness.base_url(),
        data_dir: tmp.path().to_path_buf(),
        selectors_path: None,
        json: true,
        cached: false,
    };

    run_usage(&args)
        .await
        .expect("run_usage should succeed against mock CDP");

    // 1. Verify Target.createTarget was sent with exact URL + background: true
    let ws = harness.ws_calls();
    let create_call = ws
        .iter()
        .find(|c| c.method == "Target.createTarget")
        .expect("Target.createTarget must be called");
    assert_eq!(
        create_call.params,
        json!({ "url": GEMINI_USAGE_URL, "background": true })
    );

    // 2. Verify NO foreground activation calls anywhere in HTTP or WS
    harness.assert_no_activation_calls();

    // 3. Verify temporary tab was unconditionally closed and active user tab untouched
    assert_eq!(harness.live_target_ids(), vec!["user-active-tab"]);
    assert_eq!(harness.closed_target_ids(), vec!["bg-tab-1"]);

    // 4. Verify parsed usage snapshot persisted to usage.json
    let cached = load_cached_usage(tmp.path()).expect("usage.json should be persisted");
    assert_eq!(cached.plan.as_deref(), Some("PRO"));
    assert_eq!(cached.current_usage.as_ref().unwrap().percent, 45);
    assert_eq!(cached.weekly_limit.as_ref().unwrap().percent, 12);
    assert_eq!(cached.extra_usage.as_deref(), Some("Off"));
    assert!(!cached.stale);
}

#[tokio::test]
async fn usage_run_closes_background_tab_on_auth_redirect_error_and_ws_fallback_close() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            // Also force HTTP /json/close failure so Target.closeTarget WS fallback is exercised!
            fail_http_close: true,
            page_response: MockPageResponse {
                url: "https://accounts.google.com/v3/signin".to_string(),
                ready_state: "complete".to_string(),
                body_text: "Sign in to continue".to_string(),
            },
            ..Default::default()
        },
    )
    .await;
    let tmp = TempDir::new().unwrap();

    // Pre-seed cache to verify stale fallback + unconditional close on error
    let seed = UsageSnapshot {
        fetched_at_ms: 1_766_600_000_000,
        plan: Some("PRO".to_string()),
        current_usage: Some(UsageMetric {
            label: "Current usage".to_string(),
            percent: 20,
            reset_text: None,
        }),
        weekly_limit: None,
        extra_usage: None,
        source_url: GEMINI_USAGE_URL.to_string(),
        stale: false,
        error: None,
    };
    save_cached_usage(tmp.path(), &seed).unwrap();

    let args = UsageArgs {
        cdp_url: harness.base_url(),
        data_dir: tmp.path().to_path_buf(),
        selectors_path: None,
        json: true,
        cached: false,
    };

    // With cached snapshot present, returns Ok with stale snapshot; without cache, returns Err
    run_usage(&args)
        .await
        .expect("should return Ok with stale cache on auth redirect");
    harness.assert_no_activation_calls();
    assert_eq!(harness.live_target_ids(), vec!["user-active-tab"]);
    assert_eq!(harness.closed_target_ids(), vec!["bg-tab-1"]);
    assert!(
        harness
            .ws_calls()
            .iter()
            .any(|c| c.method == "Target.closeTarget" && c.params == json!({ "targetId": "bg-tab-1" })),
        "should close via Target.closeTarget WS when HTTP /json/close fails"
    );

    // Without cached snapshot, returns Err AND still closes the temporary tab!
    let tmp_empty = TempDir::new().unwrap();
    let args_no_cache = UsageArgs {
        cdp_url: harness.base_url(),
        data_dir: tmp_empty.path().to_path_buf(),
        selectors_path: None,
        json: true,
        cached: false,
    };
    let err = run_usage(&args_no_cache)
        .await
        .expect_err("must return Err on auth redirect without cache");
    assert!(err.contains("401"), "expected 401 auth error, got: {}", err);
    harness.assert_no_activation_calls();
    assert_eq!(harness.live_target_ids(), vec!["user-active-tab"]);
    assert_eq!(harness.closed_target_ids(), vec!["bg-tab-1", "bg-tab-2"]);
}

#[tokio::test]
async fn usage_run_closes_background_tab_when_page_ws_connect_fails() {
    let harness = MockCdpHarness::start(
        vec![active_user_tab()],
        MockCdpConfig {
            fail_page_ws: true,
            ..Default::default()
        },
    )
    .await;
    let tmp = TempDir::new().unwrap();

    let args = UsageArgs {
        cdp_url: harness.base_url(),
        data_dir: tmp.path().to_path_buf(),
        selectors_path: None,
        json: true,
        cached: false,
    };

    let err = run_usage(&args)
        .await
        .expect_err("must return Err when page WS connection fails");
    assert!(
        err.contains("WebSocket"),
        "expected WS connect error, got: {}",
        err
    );
    harness.assert_no_activation_calls();
    assert_eq!(harness.live_target_ids(), vec!["user-active-tab"]);
    assert_eq!(harness.closed_target_ids(), vec!["bg-tab-1"]);
}

#[tokio::test]
async fn usage_cli_subprocess_uses_background_tab_and_never_activates() {
    let harness = MockCdpHarness::start(vec![active_user_tab()], MockCdpConfig::default()).await;
    let tmp = TempDir::new().unwrap();
    let cdp_url = harness.base_url();
    let data_dir = tmp.path().to_string_lossy().into_owned();

    let output = tokio::task::spawn_blocking(move || {
        StdCommand::new(BIN)
            .env_remove("GEMINI_WEB_ACP_CDP_URL")
            .args([
                "usage",
                "--json",
                "--cdp-url",
                &cdp_url,
                "--data-dir",
                &data_dir,
            ])
            .output()
            .expect("spawn gemini-web-acp usage")
    })
    .await
    .unwrap();

    assert!(
        output.status.success(),
        "CLI usage failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snap: UsageSnapshot = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(snap.plan.as_deref(), Some("PRO"));
    assert_eq!(snap.current_usage.as_ref().unwrap().percent, 45);
    assert_eq!(snap.weekly_limit.as_ref().unwrap().percent, 12);
    assert!(!snap.stale);

    let ws = harness.ws_calls();
    assert!(ws.iter().any(|c| {
        c.method == "Target.createTarget"
            && c.params == json!({ "url": GEMINI_USAGE_URL, "background": true })
    }));
    harness.assert_no_activation_calls();
    assert_eq!(harness.live_target_ids(), vec!["user-active-tab"]);
    assert_eq!(harness.closed_target_ids(), vec!["bg-tab-1"]);
}
