use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

#[derive(Debug, Clone, Deserialize)]
pub struct CdpVersion {
    #[serde(rename = "Browser", default)]
    pub browser: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: String,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CdpClient {
    base_url: String,
}

impl CdpClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn version(&self) -> Result<CdpVersion, String> {
        let body = cdp_http_get(&self.base_url, "/json/version").await?;
        serde_json::from_str(&body)
            .map_err(|e| format!("Failed to parse CDP /json/version response: {}", e))
    }

    pub async fn list_targets(&self) -> Result<Vec<CdpTarget>, String> {
        let body = cdp_http_get(&self.base_url, "/json/list").await?;
        serde_json::from_str(&body)
            .map_err(|e| format!("Failed to parse CDP /json/list response: {}", e))
    }

    pub async fn create_tab(&self, url: &str) -> Result<String, String> {
        let ver = self.version().await?;
        if ver.web_socket_debugger_url.is_empty() {
            return Err("CDP /json/version did not return webSocketDebuggerUrl".to_string());
        }
        let mut browser = CdpConnection::connect(&ver.web_socket_debugger_url).await?;
        let res = browser
            .call("Target.createTarget", json!({ "url": url }))
            .await?;
        let target_id = res
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("Target.createTarget did not return targetId: {}", res))?;
        Ok(target_id.to_string())
    }

    pub async fn close_tab(&self, target_id: &str) -> Result<(), String> {
        let ver = self.version().await?;
        if ver.web_socket_debugger_url.is_empty() {
            return Ok(());
        }
        let mut browser = CdpConnection::connect(&ver.web_socket_debugger_url).await?;
        let _ = browser
            .call("Target.closeTarget", json!({ "targetId": target_id }))
            .await;
        Ok(())
    }

    pub async fn connect_to_target(&self, target_id: &str) -> Result<CdpConnection, String> {
        let targets = self.list_targets().await?;
        let ws_url = targets
            .into_iter()
            .find(|t| t.id == target_id)
            .and_then(|t| t.web_socket_debugger_url)
            .unwrap_or_else(|| {
                let (host, port) = parse_http_host_port(&self.base_url)
                    .unwrap_or_else(|_| ("127.0.0.1".to_string(), 9222));
                format!("ws://{}:{}/devtools/page/{}", host, port, target_id)
            });

        let mut conn = CdpConnection::connect(&ws_url).await?;
        let _ = conn.call("Runtime.enable", json!({})).await;
        let _ = conn.call("Page.enable", json!({})).await;
        Ok(conn)
    }
}

pub struct CdpConnection {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpConnection {
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(ws_url))
            .await
            .map_err(|_| format!("Timed out connecting to CDP WebSocket '{}'", ws_url))?
            .map_err(|e| format!("Failed to connect to CDP WebSocket '{}': {}", ws_url, e))?;
        Ok(Self { ws, next_id: 1 })
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;

        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let text = serde_json::to_string(&payload)
            .map_err(|e| format!("Failed to serialize CDP request: {}", e))?;

        self.ws
            .send(Message::Text(text))
            .await
            .map_err(|e| format!("Failed to send CDP command '{}': {}", method, e))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("Timed out waiting for CDP response to '{}'", method));
            }
            let next_msg = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| format!("Timed out waiting for CDP response to '{}'", method))?;

            match next_msg {
                Some(Ok(Message::Text(raw))) => {
                    let val: Value = match serde_json::from_str(&raw) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        if let Some(err) = val.get("error") {
                            return Err(format!("CDP '{}' error: {}", method, err));
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                    // Otherwise it's an async CDP event; ignore and keep reading.
                }
                Some(Ok(Message::Ping(data))) => {
                    let _ = self.ws.send(Message::Pong(data)).await;
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(format!("CDP WebSocket closed while waiting for '{}'", method));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    return Err(format!("CDP WebSocket read error on '{}': {}", method, e));
                }
            }
        }
    }

    pub async fn evaluate_json(&mut self, expression: &str) -> Result<Value, String> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            return Err(format!("JS evaluation exception: {}", exc));
        }

        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.call("Page.navigate", json!({ "url": url })).await?;
        Ok(())
    }

    pub async fn insert_text(&mut self, text: &str) -> Result<(), String> {
        self.call("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn press_enter(&mut self) -> Result<(), String> {
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "char",
                "text": "\r"
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await?;
        Ok(())
    }
}

pub fn parse_http_host_port(base_url: &str) -> Result<(String, u16), String> {
    let stripped = base_url
        .trim()
        .strip_prefix("http://")
        .or_else(|| base_url.trim().strip_prefix("ws://"))
        .unwrap_or(base_url.trim());
    let authority = stripped.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("Invalid CDP URL '{}'", base_url));
    }

    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            let port = after
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(9222);
            return Ok((format!("[{}]", host), port));
        }
    }

    if let Some((host, port_str)) = authority.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("Invalid port in CDP URL '{}'", base_url))?;
        Ok((host.to_string(), port))
    } else {
        Ok((authority.to_string(), 9222))
    }
}

async fn cdp_http_get(base_url: &str, path: &str) -> Result<String, String> {
    let (host, port) = parse_http_host_port(base_url)?;
    let addr = format!("{}:{}", host, port);
    let mut stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&addr))
        .await
        .map_err(|_| {
            format!(
                "Timed out connecting to Chrome CDP at {} (is Chrome running with --remote-debugging-port={}?)",
                base_url, port
            )
        })?
        .map_err(|e| {
            format!(
                "Cannot connect to Chrome CDP at {} ({}). Start Chrome via 'gemini-web-acp launch-chrome' or scripts/launch-chrome.ps1.",
                base_url, e
            )
        })?;

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        path, addr
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("Failed writing CDP HTTP request: {}", e))?;

    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
        .await
        .map_err(|_| format!("Timed out reading CDP HTTP response from {}{}", base_url, path))?
        .map_err(|e| format!("Failed reading CDP HTTP response: {}", e))?;

    let raw = String::from_utf8_lossy(&buf);
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("Malformed HTTP response from {}{}", base_url, path))?;

    let status_line = head.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status_code) {
        return Err(format!(
            "CDP HTTP {}{} returned status {}: {}",
            base_url, path, status_code, body
        ));
    }

    let is_chunked = head.lines().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });

    if is_chunked {
        decode_chunked_body(body)
    } else {
        Ok(body.to_string())
    }
}

fn decode_chunked_body(raw: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = raw;
    loop {
        let (size_line, after) = match rest.split_once("\r\n") {
            Some(parts) => parts,
            None => break,
        };
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("Invalid chunked encoding size '{}': {}", size_hex, e))?;
        if size == 0 {
            break;
        }
        if after.len() < size {
            out.push_str(after);
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    Ok(out)
}
