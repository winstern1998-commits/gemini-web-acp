use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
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

    /// Close a tab via direct TCP `GET /json/close/<target_id>` (bypasses HTTP proxy).
    pub async fn close_tab_http(&self, target_id: &str) -> Result<(), String> {
        let path = format!("/json/close/{}", target_id);
        let _ = cdp_http_request(&self.base_url, "GET", &path).await?;
        Ok(())
    }

    /// Close a tab and strictly return `Err` if Chrome could not close it.
    /// Tries proxy-bypass `GET /json/close/<target_id>` first, falling back to
    /// browser WebSocket `Target.closeTarget` (verifying `success != false`).
    pub async fn close_tab_verified(&self, target_id: &str) -> Result<(), String> {
        match self.close_tab_http(target_id).await {
            Ok(()) => Ok(()),
            Err(http_err) => {
                let ver = self.version().await.map_err(|ver_err| {
                    format!(
                        "Failed to close tab '{}': HTTP error ({}); /json/version error ({})",
                        target_id, http_err, ver_err
                    )
                })?;
                if ver.web_socket_debugger_url.is_empty() {
                    return Err(format!(
                        "Failed to close tab '{}': HTTP error ({}); browser webSocketDebuggerUrl is empty",
                        target_id, http_err
                    ));
                }
                let mut browser = CdpConnection::connect(&ver.web_socket_debugger_url)
                    .await
                    .map_err(|ws_err| {
                        format!(
                            "Failed to close tab '{}': HTTP error ({}); WS connect error ({})",
                            target_id, http_err, ws_err
                        )
                    })?;
                let res = browser
                    .call("Target.closeTarget", json!({ "targetId": target_id }))
                    .await
                    .map_err(|ws_err| {
                        format!(
                            "Failed to close tab '{}': HTTP error ({}); Target.closeTarget error ({})",
                            target_id, http_err, ws_err
                        )
                    })?;
                if res.get("success").and_then(|v| v.as_bool()) == Some(false) {
                    return Err(format!(
                        "Target.closeTarget returned success=false for tab '{}'",
                        target_id
                    ));
                }
                Ok(())
            }
        }
    }

    /// Create a new tab without forcing foreground focus (tries browser WS `Target.createTarget`,
    /// falling back to proxy-bypass `PUT /json/new?<url>`).
    pub async fn create_tab_with_fallback(&self, url: &str) -> Result<String, String> {
        match self.create_tab(url).await {
            Ok(id) => Ok(id),
            Err(ws_err) => self.create_tab_http(url).await.map_err(|http_err| {
                format!(
                    "Failed to create tab for '{}': WS Target.createTarget error ({}); HTTP PUT /json/new error ({})",
                    url, ws_err, http_err
                )
            }),
        }
    }

    pub async fn activate_tab(&self, target_id: &str) -> Result<(), String> {
        let ver = self.version().await?;
        if ver.web_socket_debugger_url.is_empty() {
            return Err("CDP /json/version did not return webSocketDebuggerUrl".to_string());
        }
        let mut browser = CdpConnection::connect(&ver.web_socket_debugger_url).await?;
        browser
            .call("Target.activateTarget", json!({ "targetId": target_id }))
            .await?;
        Ok(())
    }

    /// Activate an existing tab via direct TCP `GET /json/activate/<target_id>` (bypasses HTTP proxy).
    pub async fn activate_tab_http(&self, target_id: &str) -> Result<(), String> {
        let path = format!("/json/activate/{}", target_id);
        let _ = cdp_http_request(&self.base_url, "GET", &path).await?;
        Ok(())
    }

    /// Open a new tab via direct TCP `PUT /json/new?<url>` (bypasses HTTP proxy; Chrome 111+ compatible).
    pub async fn create_tab_http(&self, url: &str) -> Result<String, String> {
        let path = format!("/json/new?{}", percent_encode_query_url(url));
        let body = cdp_http_request(&self.base_url, "PUT", &path).await?;
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Failed to parse CDP /json/new response: {}", e))?;
        let target_id = val
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("CDP /json/new did not return id: {}", body))?;
        Ok(target_id.to_string())
    }

    /// Activate an existing tab via proxy-bypass `/json/activate/<id>` (falling back to
    /// `Target.activateTarget`), plus best-effort `Page.bringToFront` if a target WS URL is provided.
    pub async fn focus_tab(&self, target_id: &str, ws_url: Option<&str>) -> Result<(), String> {
        if let Err(http_err) = self.activate_tab_http(target_id).await {
            self.activate_tab(target_id).await.map_err(|ws_err| {
                format!(
                    "Failed to activate tab '{}': HTTP error ({}); WS error ({})",
                    target_id, http_err, ws_err
                )
            })?;
        }
        if let Some(ws) = ws_url.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = tokio::time::timeout(Duration::from_millis(1500), async {
                if let Ok(mut conn) = CdpConnection::connect(ws).await {
                    let _ = conn.call("Page.bringToFront", json!({})).await;
                }
            })
            .await;
        }
        Ok(())
    }

    /// Open `url` in a new tab (via browser WS `Target.createTarget`, falling back to proxy-bypass
    /// `PUT /json/new?<url>`) and activate it.
    pub async fn open_and_activate_tab(&self, url: &str) -> Result<String, String> {
        let target_id = match self.create_tab(url).await {
            Ok(id) => id,
            Err(ws_err) => self.create_tab_http(url).await.map_err(|http_err| {
                format!(
                    "Failed to open tab for '{}': WS Target.createTarget error ({}); HTTP PUT /json/new error ({})",
                    url, ws_err, http_err
                )
            })?,
        };
        let _ = self.focus_tab(&target_id, None).await;
        Ok(target_id)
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

    pub async fn select_all_and_delete(&mut self) -> Result<(), String> {
        // Ctrl+A (modifiers: 2 = Ctrl) then Backspace
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "modifiers": 2,
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "modifiers": 2,
                "key": "a",
                "code": "KeyA",
                "windowsVirtualKeyCode": 65,
                "nativeVirtualKeyCode": 65
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8
            }),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8
            }),
        )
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

    pub async fn set_file_input_files(
        &mut self,
        selector: &str,
        files: &[String],
    ) -> Result<bool, String> {
        let _ = self.call("DOM.enable", json!({})).await;
        let doc = self.call("DOM.getDocument", json!({ "depth": 1 })).await?;
        let root_id = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "DOM.getDocument did not return root nodeId".to_string())?;
        let queried = self
            .call(
                "DOM.querySelector",
                json!({
                    "nodeId": root_id,
                    "selector": selector
                }),
            )
            .await?;
        let node_id = queried.get("nodeId").and_then(|v| v.as_i64()).unwrap_or(0);
        if node_id <= 0 {
            return Ok(false);
        }
        self.call(
            "DOM.setFileInputFiles",
            json!({
                "nodeId": node_id,
                "files": files
            }),
        )
        .await?;
        Ok(true)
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

fn percent_encode_query_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for b in url.as_bytes() {
        match *b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b':'
            | b'/'
            | b'?'
            | b'&'
            | b'='
            | b'#'
            | b'+'
            | b'%' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

async fn cdp_http_get(base_url: &str, path: &str) -> Result<String, String> {
    cdp_http_request(base_url, "GET", path).await
}

async fn cdp_http_request(base_url: &str, method: &str, path: &str) -> Result<String, String> {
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
        "{} {} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        method, path, addr
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("Failed writing CDP HTTP request: {}", e))?;

    let (status_code, body) =
        tokio::time::timeout(Duration::from_secs(5), read_http_response(&mut stream))
            .await
            .map_err(|_| {
                format!(
                    "Timed out reading CDP HTTP response from {}{}",
                    base_url, path
                )
            })??;

    if !(200..300).contains(&status_code) {
        return Err(format!(
            "CDP HTTP {} {}{} returned status {}: {}",
            method, base_url, path, status_code, body
        ));
    }

    Ok(body)
}

/// Read an HTTP/1.x response respecting `Content-Length` and `Transfer-Encoding: chunked`
/// without waiting for TCP EOF (Chrome's DevTools HTTP server keeps connections open).
pub async fn read_http_response<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u16, String), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos;
        }
        let n = reader
            .read(&mut tmp)
            .await
            .map_err(|e| format!("Failed reading CDP HTTP response: {}", e))?;
        if n == 0 {
            return Err("Malformed HTTP response: EOF before headers completed".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut body_buf = buf[header_end + 4..].to_vec();

    let status_line = head.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("Malformed HTTP status line: '{}'", status_line))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim();
            if lower == "content-length" {
                if let Ok(len) = val.parse::<usize>() {
                    content_length = Some(len);
                }
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    let body_bytes = if is_chunked {
        read_chunked_body(reader, body_buf).await?
    } else if let Some(expected_len) = content_length {
        while body_buf.len() < expected_len {
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("Failed reading CDP HTTP body: {}", e))?;
            if n == 0 {
                return Err(format!(
                    "Unexpected EOF reading HTTP body: got {} of {} bytes",
                    body_buf.len(),
                    expected_len
                ));
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
        body_buf.truncate(expected_len);
        body_buf
    } else {
        loop {
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("Failed reading CDP HTTP body: {}", e))?;
            if n == 0 {
                break;
            }
            body_buf.extend_from_slice(&tmp[..n]);
        }
        body_buf
    };

    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Ok((status_code, body))
}

async fn read_chunked_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 4096];

    loop {
        // Ensure we have the chunk-size line terminated by CRLF
        let line_end = loop {
            if let Some(rel) = find_crlf(&buf[cursor..]) {
                break cursor + rel;
            }
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("Failed reading chunked HTTP body: {}", e))?;
            if n == 0 {
                return Err("Unexpected EOF reading chunked size line".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let size_line = String::from_utf8_lossy(&buf[cursor..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("Invalid chunked encoding size '{}': {}", size_hex, e))?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            // Read optional trailer headers / terminating CRLF
            while buf.len().saturating_sub(cursor) < 2 {
                let n = reader
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("Failed reading chunked trailer: {}", e))?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            break;
        }

        // Ensure full chunk payload + trailing CRLF are buffered
        let needed = cursor + chunk_size + 2;
        while buf.len() < needed {
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("Failed reading chunked payload: {}", e))?;
            if n == 0 {
                return Err("Unexpected EOF inside chunked HTTP payload".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        out.extend_from_slice(&buf[cursor..cursor + chunk_size]);
        cursor += chunk_size + 2;
    }

    Ok(out)
}

fn find_crlf_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(data: &[u8]) -> Option<usize> {
    data.windows(2).position(|w| w == b"\r\n")
}
