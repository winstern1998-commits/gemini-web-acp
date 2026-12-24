use crate::config::{build_config_options, AppConfig, DeliveryMode, ModelChoice};
use crate::gemini_web::{GeminiError, GeminiWebManager};
use crate::selectors::SelectorsConfig;
use crate::session::{now_secs, SessionStore, TurnRecord};
use crate::state_machine::CaptureEvent;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex};

pub struct AcpServer {
    config: AppConfig,
    store: Arc<Mutex<SessionStore>>,
    web: Option<Arc<GeminiWebManager>>,
    active_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    out_tx: mpsc::UnboundedSender<String>,
}

pub async fn run_acp_stdio(config: AppConfig) -> Result<(), String> {
    let store = SessionStore::new(&config.data_dir)?;
    let web = if config.mock {
        eprintln!(
            "[gemini-web-acp] starting ACP v1 stdio server in MOCK mode (delivery={}, default_model={}, data_dir={})",
            config.delivery_mode.as_str(),
            config.default_model.as_str(),
            config.data_dir.display()
        );
        None
    } else {
        let loaded = SelectorsConfig::load(config.selectors_path.as_deref(), &config.data_dir)?;
        eprintln!(
            "[gemini-web-acp] starting ACP v1 stdio server (cdp={}, delivery={}, default_model={}, selectors={}, data_dir={})",
            config.cdp_url,
            config.delivery_mode.as_str(),
            config.default_model.as_str(),
            loaded.source,
            config.data_dir.display()
        );
        Some(Arc::new(GeminiWebManager::new(
            config.cdp_url.clone(),
            loaded.config,
            config.delivery_mode,
        )))
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    // Dedicated stdout writer task: guarantees strictly serialized newline-delimited JSON-RPC 2.0
    let writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if let Err(e) = stdout.write_all(line.as_bytes()).await {
                eprintln!("[gemini-web-acp] stdout write error: {}", e);
                break;
            }
            if let Err(e) = stdout.write_all(b"\n").await {
                eprintln!("[gemini-web-acp] stdout newline write error: {}", e);
                break;
            }
            if let Err(e) = stdout.flush().await {
                eprintln!("[gemini-web-acp] stdout flush error: {}", e);
                break;
            }
        }
    });

    let server = Arc::new(AcpServer {
        config,
        store: Arc::new(Mutex::new(store)),
        web,
        active_cancels: Arc::new(Mutex::new(HashMap::new())),
        out_tx,
    });

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[gemini-web-acp] invalid JSON-RPC line: {}", e);
                server.send_error(Value::Null, -32700, format!("Parse error: {}", e), None);
                continue;
            }
        };

        server.handle_message(msg).await;
    }

    // Cancel any in-flight tasks on stdin EOF
    {
        let cancels = server.active_cancels.lock().await;
        for tx in cancels.values() {
            let _ = tx.send(true);
        }
    }

    drop(server);
    let _ = writer_handle.await;
    Ok(())
}

impl AcpServer {
    async fn handle_message(self: &Arc<Self>, msg: Value) {
        let id = msg.get("id").cloned();
        let method = match msg.get("method").and_then(|m| m.as_str()) {
            Some(m) => m.to_string(),
            None => {
                if let Some(req_id) = id {
                    self.send_error(
                        req_id,
                        -32600,
                        "Invalid Request: missing method".to_string(),
                        None,
                    );
                }
                return;
            }
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method.as_str() {
            "initialize" => {
                let res = json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": {
                            "embeddedContext": true
                        }
                    },
                    "agentInfo": {
                        "name": "gemini-web-acp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "authMethods": []
                });
                if let Some(req_id) = id {
                    self.send_result(req_id, res);
                }
            }
            "initialized" | "notifications/initialized" => {
                // Standard client notification; no response needed.
            }
            "session/new" => {
                let cwd = params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        std::env::current_dir()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| ".".to_string())
                    });

                let created = {
                    let store = self.store.lock().await;
                    store.create(cwd, self.config.default_model)
                };

                match created {
                    Ok(rec) => {
                        let res = json!({
                            "sessionId": rec.session_id,
                            "configOptions": build_config_options(rec.model)
                        });
                        if let Some(req_id) = id {
                            self.send_result(req_id, res);
                        }
                    }
                    Err(e) => {
                        if let Some(req_id) = id {
                            self.send_error(req_id, -32603, e, None);
                        }
                    }
                }
            }
            "session/set_config_option" => {
                let session_id = match params.get("sessionId").and_then(|v| v.as_str()) {
                    Some(s) => s.to_string(),
                    None => {
                        if let Some(req_id) = id {
                            self.send_error(
                                req_id,
                                -32602,
                                "Missing required parameter: sessionId".to_string(),
                                None,
                            );
                        }
                        return;
                    }
                };
                let config_id = params
                    .get("configId")
                    .or_else(|| params.get("optionId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let value = params.get("value").and_then(|v| v.as_str()).unwrap_or("");

                if config_id != "model" {
                    if let Some(req_id) = id {
                        self.send_error(
                            req_id,
                            -32602,
                            format!("Unsupported configId '{}': only 'model' is supported", config_id),
                            None,
                        );
                    }
                    return;
                }

                let model = match ModelChoice::parse(value) {
                    Ok(m) => m,
                    Err(e) => {
                        if let Some(req_id) = id {
                            self.send_error(req_id, -32602, e, None);
                        }
                        return;
                    }
                };

                let updated = {
                    let store = self.store.lock().await;
                    match store.load(&session_id) {
                        Ok(Some(mut rec)) => {
                            rec.model = model;
                            rec.updated_at_secs = now_secs();
                            store.save(&rec).map(|_| rec)
                        }
                        Ok(None) => Err(format!("Session '{}' not found", session_id)),
                        Err(e) => Err(e),
                    }
                };

                match updated {
                    Ok(rec) => {
                        if let Some(req_id) = id {
                            self.send_result(
                                req_id,
                                json!({
                                    "configOptions": build_config_options(rec.model)
                                }),
                            );
                        }
                    }
                    Err(e) => {
                        if let Some(req_id) = id {
                            self.send_error(req_id, -32602, e, None);
                        }
                    }
                }
            }
            "session/load" => {
                let session_id = match params.get("sessionId").and_then(|v| v.as_str()) {
                    Some(s) => s.to_string(),
                    None => {
                        if let Some(req_id) = id {
                            self.send_error(
                                req_id,
                                -32602,
                                "Missing required parameter: sessionId".to_string(),
                                None,
                            );
                        }
                        return;
                    }
                };

                let loaded = {
                    let store = self.store.lock().await;
                    store.load(&session_id)
                };

                match loaded {
                    Ok(Some(rec)) => {
                        // Replay saved history as session/update notifications BEFORE returning session/load result
                        for turn in &rec.history {
                            if !turn.user.is_empty() {
                                self.send_session_update(
                                    &rec.session_id,
                                    "user_message_chunk",
                                    &turn.user,
                                );
                            }
                            if !turn.thoughts.is_empty() {
                                let joined = format!("{}\n", turn.thoughts.join("\n"));
                                self.send_session_update(
                                    &rec.session_id,
                                    "agent_thought_chunk",
                                    &joined,
                                );
                            }
                            if !turn.assistant.is_empty() {
                                self.send_session_update(
                                    &rec.session_id,
                                    "agent_message_chunk",
                                    &turn.assistant,
                                );
                            }
                        }

                        if let Some(req_id) = id {
                            self.send_result(
                                req_id,
                                json!({
                                    "configOptions": build_config_options(rec.model)
                                }),
                            );
                        }
                    }
                    Ok(None) => {
                        if let Some(req_id) = id {
                            self.send_error(
                                req_id,
                                -32602,
                                format!("Session '{}' not found", session_id),
                                None,
                            );
                        }
                    }
                    Err(e) => {
                        if let Some(req_id) = id {
                            self.send_error(req_id, -32603, e, None);
                        }
                    }
                }
            }
            "session/cancel" => {
                if let Some(session_id) = params.get("sessionId").and_then(|v| v.as_str()) {
                    let cancels = self.active_cancels.lock().await;
                    if let Some(tx) = cancels.get(session_id) {
                        let _ = tx.send(true);
                    }
                }
                if let Some(req_id) = id {
                    self.send_result(req_id, json!({}));
                }
            }
            "session/prompt" => {
                let req_id = match id {
                    Some(i) => i,
                    None => return,
                };
                let session_id = match params.get("sessionId").and_then(|v| v.as_str()) {
                    Some(s) => s.to_string(),
                    None => {
                        self.send_error(
                            req_id,
                            -32602,
                            "Missing required parameter: sessionId".to_string(),
                            None,
                        );
                        return;
                    }
                };
                let prompt_text = extract_prompt_text(params.get("prompt"));
                if prompt_text.trim().is_empty() {
                    self.send_error(
                        req_id,
                        -32602,
                        "Empty prompt content".to_string(),
                        None,
                    );
                    return;
                }

                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server.handle_prompt(req_id, session_id, prompt_text).await;
                });
            }
            other => {
                eprintln!("[gemini-web-acp] unsupported method: {}", other);
                if let Some(req_id) = id {
                    self.send_error(
                        req_id,
                        -32601,
                        format!("Method not found: {}", other),
                        None,
                    );
                }
            }
        }
    }

    async fn handle_prompt(
        self: &Arc<Self>,
        req_id: Value,
        session_id: String,
        prompt_text: String,
    ) {
        let session = {
            let store = self.store.lock().await;
            store.load(&session_id)
        };

        let mut rec = match session {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.send_error(
                    req_id,
                    -32602,
                    format!("Session '{}' not found", session_id),
                    None,
                );
                return;
            }
            Err(e) => {
                self.send_error(req_id, -32603, e, None);
                return;
            }
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut cancels = self.active_cancels.lock().await;
            if let Some(prev) = cancels.insert(session_id.clone(), cancel_tx) {
                let _ = prev.send(true);
            }
        }

        let outcome = if self.config.mock {
            self.run_mock_prompt(&rec.session_id, &prompt_text, rec.model, cancel_rx)
                .await
        } else if let Some(web) = &self.web {
            let server_for_events = Arc::clone(self);
            let sid_for_events = rec.session_id.clone();
            let store_for_url = Arc::clone(&self.store);
            let sid_for_url = rec.session_id.clone();

            web.run_prompt(
                &rec.session_id,
                &prompt_text,
                rec.model,
                rec.conversation_url.as_deref(),
                cancel_rx,
                move |ev| match ev {
                    CaptureEvent::ThoughtChunk(text) => {
                        server_for_events.send_session_update(
                            &sid_for_events,
                            "agent_thought_chunk",
                            &text,
                        );
                    }
                    CaptureEvent::MessageChunk(text) => {
                        server_for_events.send_session_update(
                            &sid_for_events,
                            "agent_message_chunk",
                            &text,
                        );
                    }
                },
                move |new_url| {
                    let store = Arc::clone(&store_for_url);
                    let sid = sid_for_url.clone();
                    tokio::spawn(async move {
                        let s = store.lock().await;
                        if let Ok(Some(mut r)) = s.load(&sid) {
                            r.conversation_url = Some(new_url);
                            r.updated_at_secs = now_secs();
                            let _ = s.save(&r);
                        }
                    });
                },
            )
            .await
        } else {
            Err(GeminiError::Internal(
                "GeminiWebManager not initialized".to_string(),
            ))
        };

        // Remove active cancel entry
        {
            let mut cancels = self.active_cancels.lock().await;
            cancels.remove(&session_id);
        }

        match outcome {
            Ok(result) => {
                // Persist completed turn into local session store
                {
                    let store = self.store.lock().await;
                    if let Ok(Some(latest)) = store.load(&session_id) {
                        rec = latest;
                    }
                    if let Some(url) = result.conversation_url {
                        rec.conversation_url = Some(url);
                    }
                    rec.history.push(TurnRecord {
                        user: prompt_text,
                        thoughts: result.thoughts,
                        assistant: result.full_markdown,
                        timestamp_secs: now_secs(),
                    });
                    rec.updated_at_secs = now_secs();
                    if let Err(e) = store.save(&rec) {
                        eprintln!("[gemini-web-acp] failed to save session history: {}", e);
                    }
                }

                self.send_result(req_id, json!({ "stopReason": "end_turn" }));
            }
            Err(GeminiError::Cancelled) => {
                self.send_result(req_id, json!({ "stopReason": "cancelled" }));
            }
            Err(GeminiError::AuthRequired {
                message,
                url,
                reason,
            }) => {
                // Best-effort auto-reveal of dedicated Chrome window so user can sign in immediately
                match crate::window_ctrl::show_chrome_windows(
                    &self.config.cdp_url,
                    &self.config.data_dir,
                ) {
                    Ok(summary) => {
                        eprintln!(
                            "[gemini-web-acp] auth required (401): auto-revealed {} dedicated Chrome window(s)",
                            summary.affected_windows
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "[gemini-web-acp] auth required (401): could not auto-reveal Chrome window: {}",
                            e
                        );
                    }
                }
                self.send_error(
                    req_id,
                    401,
                    message,
                    Some(json!({ "kind": "auth_required", "url": url, "reason": reason })),
                );
            }
            Err(GeminiError::Transport(msg)) => {
                self.send_error(
                    req_id,
                    -32002,
                    msg,
                    Some(json!({ "kind": "cdp_unreachable", "cdpUrl": self.config.cdp_url })),
                );
            }
            Err(GeminiError::Internal(msg)) => {
                self.send_error(req_id, -32000, msg, None);
            }
        }
    }

    async fn run_mock_prompt(
        &self,
        session_id: &str,
        prompt_text: &str,
        model: ModelChoice,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<crate::gemini_web::PromptRunResult, GeminiError> {
        let delay_ms: u64 = std::env::var("GEMINI_WEB_ACP_MOCK_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);

        let thoughts = vec![
            format!("Reviewing request with {}...", model.display_name()),
            "[Tool] Http Only Sandbox Bridge".to_string(),
            "Complete".to_string(),
        ];

        for step in &thoughts {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }
            self.send_session_update(session_id, "agent_thought_chunk", &format!("{}\n", step));
            if sleep_or_cancel(delay_ms, &mut cancel_rx).await {
                return Err(GeminiError::Cancelled);
            }
        }

        let summary_line: String = prompt_text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();

        let chunks = vec![
            format!("### Gemini Web Mock Response ({})\n\n", model.display_name()),
            format!("Received prompt: `{}`\n\n", summary_line.replace('`', "'")),
            "```rust\nfn status() -> &'static str {\n    \"gemini-web-acp mock ok\"\n}\n```"
                .to_string(),
        ];

        let full_markdown = chunks.concat();

        match self.config.delivery_mode {
            DeliveryMode::Stream => {
                for chunk in &chunks {
                    if *cancel_rx.borrow() {
                        return Err(GeminiError::Cancelled);
                    }
                    self.send_session_update(session_id, "agent_message_chunk", chunk);
                    if sleep_or_cancel(delay_ms, &mut cancel_rx).await {
                        return Err(GeminiError::Cancelled);
                    }
                }
            }
            DeliveryMode::Final => {
                if sleep_or_cancel(delay_ms * 2, &mut cancel_rx).await {
                    return Err(GeminiError::Cancelled);
                }
                self.send_session_update(session_id, "agent_message_chunk", &full_markdown);
            }
        }

        let short_id: String = session_id.chars().take(8).collect();
        Ok(crate::gemini_web::PromptRunResult {
            full_markdown,
            thoughts,
            conversation_url: Some(format!("https://gemini.google.com/app/mock-{}", short_id)),
        })
    }

    fn send_session_update(&self, session_id: &str, update_type: &str, text: &str) {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": update_type,
                    "content": {
                        "type": "text",
                        "text": text
                    }
                }
            }
        });
        if let Ok(line) = serde_json::to_string(&notif) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_result(&self, id: Value, result: Value) {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        });
        if let Ok(line) = serde_json::to_string(&resp) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_error(&self, id: Value, code: i64, message: String, data: Option<Value>) {
        let mut err = json!({
            "code": code,
            "message": message
        });
        if let Some(d) = data {
            err["data"] = d;
        }
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": err
        });
        if let Ok(line) = serde_json::to_string(&resp) {
            let _ = self.out_tx.send(line);
        }
    }
}

async fn sleep_or_cancel(delay_ms: u64, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return true;
    }
    if delay_ms == 0 {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => *cancel_rx.borrow(),
        res = cancel_rx.changed() => res.is_ok() && *cancel_rx.borrow(),
    }
}

/// Extract clean user prompt text from ACP v1 `prompt` content blocks.
/// Supports `text`, `resource_link`, embedded `resource`, and other block types.
pub fn extract_prompt_text(prompt_val: Option<&Value>) -> String {
    let Some(val) = prompt_val else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(blocks) = val.as_array() else {
        return String::new();
    };

    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match btype {
            "text" => {
                if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
            "resource_link" => {
                let uri = block.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if !name.is_empty() && !uri.is_empty() {
                    parts.push(format!("[File: {}]({})", name, uri));
                } else if !uri.is_empty() {
                    parts.push(format!("[File: {}]", uri));
                } else if !name.is_empty() {
                    parts.push(format!("[File: {}]", name));
                }
            }
            "resource" => {
                if let Some(res) = block.get("resource") {
                    let uri = res.get("uri").and_then(|v| v.as_str()).unwrap_or("resource");
                    let mime = res.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(text) = res.get("text").and_then(|v| v.as_str()) {
                        let lang = mime_to_fence_lang(mime, uri);
                        parts.push(format!(
                            "--- Context: {} ---\n```{}\n{}\n```",
                            uri, lang, text
                        ));
                    } else {
                        parts.push(format!("[Embedded resource: {}]", uri));
                    }
                }
            }
            "image" => {
                let mime = block
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("image");
                parts.push(format!("[Attached image: {}]", mime));
            }
            _ => {
                if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }

    parts.join("\n\n")
}

fn mime_to_fence_lang(mime: &str, uri: &str) -> &'static str {
    let lower_uri = uri.to_ascii_lowercase();
    if lower_uri.ends_with(".rs") {
        "rust"
    } else if lower_uri.ends_with(".ts") || lower_uri.ends_with(".tsx") {
        "typescript"
    } else if lower_uri.ends_with(".js") || lower_uri.ends_with(".jsx") {
        "javascript"
    } else if lower_uri.ends_with(".py") {
        "python"
    } else if lower_uri.ends_with(".json") || mime.contains("json") {
        "json"
    } else if lower_uri.ends_with(".toml") {
        "toml"
    } else if lower_uri.ends_with(".ps1") {
        "powershell"
    } else if lower_uri.ends_with(".md") || mime.contains("markdown") {
        "markdown"
    } else {
        ""
    }
}
