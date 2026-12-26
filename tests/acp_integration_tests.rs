use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

struct RpcClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl RpcClient {
    fn spawn(data_dir: &Path, extra_args: &[&str], mock_delay_ms: u64) -> Self {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("GEMINI_WEB_ACP_CDP_URL")
            .arg("--acp")
            .arg("--approval-mode")
            .arg("default")
            .arg("--mock")
            .arg("--data-dir")
            .arg(data_dir)
            .args(extra_args)
            .env("GEMINI_WEB_ACP_MOCK_DELAY_MS", mock_delay_ms.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("failed to spawn gemini-web-acp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        writeln!(self.stdin, "{}", line).expect("write to stdin");
        self.stdin.flush().expect("flush stdin");
    }

    fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "unexpected EOF from gemini-web-acp stdout");
        serde_json::from_str(line.trim()).unwrap_or_else(|e| {
            panic!("stdout emitted non-JSON line ({}): {:?}", e, line);
        })
    }

    fn read_until_id(&mut self, expected_id: u64) -> (Vec<Value>, Value) {
        let mut notifications = Vec::new();
        loop {
            let msg = self.read_msg();
            if msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
                return (notifications, msg);
            }
            notifications.push(msg);
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait for child");
        assert!(status.success(), "child exited with {:?}", status);
    }
}

#[test]
fn version_satisfies_orca_minimum_0_68_0() {
    let out = Command::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let trimmed = stdout.trim();
    assert_eq!(
        trimmed,
        format!("0.68.0 (gemini-web-acp {})", env!("CARGO_PKG_VERSION"))
    );

    // Parse leading semver and confirm >= 0.68.0
    let ver_part = trimmed.split_whitespace().next().unwrap();
    let nums: Vec<u32> = ver_part
        .split('.')
        .map(|p| p.parse::<u32>().unwrap())
        .collect();
    assert_eq!(nums.len(), 3);
    assert!((nums[0], nums[1], nums[2]) >= (0, 68, 0));
}

#[test]
fn acp_v1_end_to_end_lifecycle_and_session_load_replay() {
    let tmp = TempDir::new().unwrap();

    // 1. First process: initialize -> session/new -> set_config_option -> prompt
    let mut client = RpcClient::spawn(tmp.path(), &["--unknown-orca-flag", "ignored"], 10);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    assert_eq!(init_resp["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        init_resp["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    assert_eq!(
        init_resp["result"]["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "gemini-web-acp");
    assert_eq!(init_resp["result"]["authMethods"], json!([]));

    // session/new
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": "D:/Other/projects/gemini-web-acp",
            "mcpServers": []
        }
    }));
    let (_, new_resp) = client.read_until_id(2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    assert!(!session_id.is_empty());
    let cfg_opts = &new_resp["result"]["configOptions"];
    assert_eq!(cfg_opts[0]["id"], "model");
    assert_eq!(cfg_opts[0]["category"], "model");
    assert_eq!(cfg_opts[0]["type"], "select");
    assert_eq!(cfg_opts[0]["currentValue"], "neon");
    let option_values: Vec<&str> = cfg_opts[0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(option_values, vec!["helium", "neon", "carbon"]);

    // session/set_config_option -> switch model to carbon
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": "model",
            "value": "carbon"
        }
    }));
    let (_, set_resp) = client.read_until_id(3);
    assert_eq!(
        set_resp["result"]["configOptions"][0]["currentValue"],
        "carbon"
    );

    // session/prompt with text + resource_link + embedded resource
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "Explain this Rust crate" },
                { "type": "resource_link", "name": "Cargo.toml", "uri": "file:///Cargo.toml" },
                {
                    "type": "resource",
                    "resource": {
                        "uri": "file:///src/lib.rs",
                        "mimeType": "text/plain",
                        "text": "pub fn hi() {}"
                    }
                }
            ]
        }
    }));
    let (prompt_notifs, prompt_resp) = client.read_until_id(4);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    let thoughts: Vec<String> = prompt_notifs
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "agent_thought_chunk")
        .map(|n| n["params"]["update"]["content"]["text"].as_str().unwrap().to_string())
        .collect();
    let messages: Vec<String> = prompt_notifs
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|n| n["params"]["update"]["content"]["text"].as_str().unwrap().to_string())
        .collect();

    assert!(thoughts.len() >= 3, "expected thought chunks: {:?}", thoughts);
    assert!(
        thoughts.iter().any(|t| t.contains("Http Only Sandbox Bridge")),
        "expected tool badge thought chunk: {:?}",
        thoughts
    );
    assert!(
        thoughts.iter().any(|t| t.contains("Complete")),
        "expected Complete marker: {:?}",
        thoughts
    );
    assert!(
        messages.len() >= 2,
        "expected streamed message chunks: {:?}",
        messages
    );
    let combined_msg = messages.concat();
    assert!(combined_msg.contains("Carbon - Code and complex work"));
    assert!(combined_msg.contains("Explain this Rust crate"));

    client.shutdown();

    // 2. Second fresh process: session/load replays history BEFORE session/load result
    let mut client2 = RpcClient::spawn(tmp.path(), &[], 10);
    client2.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/load",
        "params": { "sessionId": session_id }
    }));
    let (replay_notifs, load_resp) = client2.read_until_id(10);
    assert_eq!(
        load_resp["result"]["configOptions"][0]["currentValue"],
        "carbon"
    );

    let replay_types: Vec<&str> = replay_notifs
        .iter()
        .map(|n| n["params"]["update"]["sessionUpdate"].as_str().unwrap())
        .collect();
    assert_eq!(
        replay_types,
        vec![
            "user_message_chunk",
            "agent_thought_chunk",
            "agent_message_chunk"
        ],
        "session/load must replay saved user/thought/assistant history BEFORE returning result"
    );

    let replayed_user = replay_notifs[0]["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(replayed_user.contains("Explain this Rust crate"));
    assert!(replayed_user.contains("Cargo.toml"));
    assert!(replayed_user.contains("pub fn hi() {}"));

    client2.shutdown();
}

#[test]
fn acp_v1_session_cancel_stops_inflight_prompt() {
    let tmp = TempDir::new().unwrap();
    // Use slower mock delay so we deterministically cancel mid-prompt
    let mut client = RpcClient::spawn(tmp.path(), &[], 200);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/new",
        "params": { "cwd": "." }
    }));
    let (_, new_resp) = client.read_until_id(1);
    let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "Long running task" }]
        }
    }));

    // Wait for first thought chunk notification so prompt is definitely in-flight
    let first_notif = client.read_msg();
    assert_eq!(first_notif["method"], "session/update");
    assert_eq!(
        first_notif["params"]["update"]["sessionUpdate"],
        "agent_thought_chunk"
    );

    // Send session/cancel notification
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    }));

    let (_, cancel_resp) = client.read_until_id(2);
    assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");

    client.shutdown();
}

#[test]
fn acp_v1_final_delivery_mode_emits_single_message_chunk() {
    let tmp = TempDir::new().unwrap();
    let mut client = RpcClient::spawn(tmp.path(), &["--delivery-mode", "final"], 5);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/new",
        "params": { "cwd": "." }
    }));
    let (_, new_resp) = client.read_until_id(1);
    let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "Hello final mode" }]
        }
    }));

    let (notifs, resp) = client.read_until_id(2);
    assert_eq!(resp["result"]["stopReason"], "end_turn");
    let msg_chunks: Vec<&Value> = notifs
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .collect();
    assert_eq!(msg_chunks.len(), 1, "final mode should emit exactly one message chunk");

    client.shutdown();
}

#[test]
fn cdp_unreachable_returns_non_401_transport_error_code() {
    let tmp = TempDir::new().unwrap();
    // Pick a closed local port by binding & dropping a TcpListener
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut cmd = Command::new(BIN);
    cmd.env_remove("GEMINI_WEB_ACP_CDP_URL")
        .arg("--acp")
        .arg("--approval-mode")
        .arg("default")
        .arg("--no-auto-launch")
        .arg("--cdp-url")
        .arg(format!("http://127.0.0.1:{}", closed_port))
        .arg("--data-dir")
        .arg(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn live-mode binary");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send = |stdin: &mut ChildStdin, val: &Value| {
        writeln!(stdin, "{}", serde_json::to_string(val).unwrap()).unwrap();
        stdin.flush().unwrap();
    };
    let read_id = |stdout: &mut BufReader<ChildStdout>, id: u64| -> Value {
        loop {
            let mut line = String::new();
            let n = stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF");
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                return v;
            }
        }
    };

    send(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": "." } }),
    );
    let new_resp = read_id(&mut stdout, 1);
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "hello" }]
            }
        }),
    );
    let err_resp = read_id(&mut stdout, 2);
    let code = err_resp["error"]["code"].as_i64().expect("error code");
    assert_eq!(
        code, -32002,
        "CDP unreachable must return -32002 (NOT -32000 auth error): {:?}",
        err_resp
    );
    assert_eq!(err_resp["error"]["data"]["kind"], "cdp_unreachable");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}


#[test]
fn session_load_replays_history_with_google_wrapped_links_unwrapped() {
    let dir = TempDir::new().unwrap();
    let store = gemini_web_acp::session::SessionStore::new(dir.path()).unwrap();
    let mut rec = store
        .create_with_mode(
            dir.path().to_string_lossy().to_string(),
            gemini_web_acp::config::ModelChoice::Neon,
            gemini_web_acp::config::SessionMode::Task,
        )
        .unwrap();
    rec.history.push(gemini_web_acp::session::TurnRecord {
        user: "List Orca items".to_string(),
        thoughts: vec![],
        timestamp_secs: 0,
        assistant: "See [Item 15](https://www.google.com/search?q=item:15), [Item 16](https://www.google.com/search?q=item%3A16), and [Rust](https://www.google.com/search?q=rust+tokio).".to_string(),
    });
    store.save(&rec).unwrap();

    let mut client = RpcClient::spawn(dir.path(), &[], 1);
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert!(init_resp.get("result").is_some());

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/load",
        "params": { "sessionId": rec.session_id }
    }));
    let (notifs, load_resp) = client.read_until_id(2);
    assert!(load_resp.get("result").is_some());

    let replayed_agent_text: String = notifs
        .iter()
        .filter(|n| {
            n.pointer("/params/update/sessionUpdate")
                .and_then(|v| v.as_str())
                == Some("agent_message_chunk")
        })
        .filter_map(|n| {
            n.pointer("/params/update/content/text")
                .and_then(|v| v.as_str())
        })
        .collect();

    assert_eq!(
        replayed_agent_text,
        "See [Item 15](item:15), [Item 16](item:16), and [Rust](https://www.google.com/search?q=rust+tokio)."
    );

    client.shutdown();
}
fn wait_for_exit_within(child: &mut Child, timeout: std::time::Duration) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait child") {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "gemini-web-acp failed to exit within {:?} (killed to prevent zombie leak)",
                timeout
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[test]
fn acp_exits_cleanly_within_3s_on_stdin_eof() {
    let tmp = TempDir::new().unwrap();
    let mut client = RpcClient::spawn(tmp.path(), &[], 10);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": ".", "mcpServers": [] }
    }));
    let (_, new_resp) = client.read_until_id(2);
    let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "EOF lifecycle test" }]
        }
    }));
    let (_, prompt_resp) = client.read_until_id(3);
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");

    let RpcClient {
        mut child,
        stdin,
        stdout: _stdout,
    } = client;
    drop(stdin);

    let status = wait_for_exit_within(&mut child, std::time::Duration::from_secs(3));
    assert!(
        status.success(),
        "expected clean exit on stdin EOF, got {:?}",
        status
    );
}

#[test]
fn acp_exits_cleanly_within_3s_on_stdin_eof_during_inflight_prompt() {
    let tmp = TempDir::new().unwrap();
    // Long mock delay so the prompt task is actively in-flight holding Arc<AcpServer>
    let mut client = RpcClient::spawn(tmp.path(), &[], 5000);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "session/new",
        "params": { "cwd": ".", "mcpServers": [] }
    }));
    let (_, new_resp) = client.read_until_id(1);
    let session_id = new_resp["result"]["sessionId"].as_str().unwrap().to_string();

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "In-flight prompt when stdin closes" }]
        }
    }));

    // Wait for first thought chunk so the spawned prompt task is definitely running
    let first = client.read_msg();
    assert_eq!(first["method"], "session/update");

    let RpcClient {
        mut child,
        stdin,
        stdout: _stdout,
    } = client;
    drop(stdin);

    let status = wait_for_exit_within(&mut child, std::time::Duration::from_secs(3));
    assert!(
        status.success(),
        "expected clean exit on stdin EOF during in-flight prompt, got {:?}",
        status
    );
}

#[test]
fn acp_exits_cleanly_within_3s_when_stdout_breaks_while_stdin_stays_open() {
    let tmp = TempDir::new().unwrap();
    let mut client = RpcClient::spawn(tmp.path(), &[], 10);

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": 1 }
    }));
    let (_, init_resp) = client.read_until_id(1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);

    // Close stdout while deliberately keeping stdin OPEN
    let RpcClient {
        mut child,
        mut stdin,
        stdout,
    } = client;
    drop(stdout);

    // Trigger a response write to the broken stdout pipe
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": 1 }
        })
    )
    .expect("write to open stdin");
    stdin.flush().expect("flush open stdin");

    // Process must exit promptly even though `stdin` is still held open
    let status = wait_for_exit_within(&mut child, std::time::Duration::from_secs(3));
    drop(stdin);
    assert!(
        status.success(),
        "expected clean exit on broken stdout pipe, got {:?}",
        status
    );
}
