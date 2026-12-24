use crate::config::{build_config_options, AppConfig, DeliveryMode, ModelChoice, SessionMode};
use crate::gemini_web::{GeminiError, GeminiWebManager};
use crate::selectors::SelectorsConfig;
use crate::session::{now_secs, SessionStore, TurnRecord};
use crate::skills_index::{discover_skills_with_bot, DEFAULT_MAX_SKILLS};
use crate::state_machine::CaptureEvent;
use crate::workspace_context::{OrcaHostEnv, WorkspaceContextsConfig};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageAttachment {
    Base64 { data: String, mime_type: String },
    LocalPath { path: PathBuf, mime_type: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptPayload {
    pub text: String,
    pub images: Vec<ImageAttachment>,
}

/// Holds file paths ready for CDP `DOM.setFileInputFiles` and cleans up any
/// temporary files materialized from base64 on `Drop`.
#[derive(Debug)]
pub struct MaterializedImages {
    pub file_paths: Vec<String>,
    temp_files: Vec<PathBuf>,
}

impl Drop for MaterializedImages {
    fn drop(&mut self) {
        for p in &self.temp_files {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub fn materialize_images(images: &[ImageAttachment]) -> Result<MaterializedImages, String> {
    let temp_root = std::env::temp_dir().join("gemini-web-acp-uploads");
    materialize_images_in_dir(images, &temp_root)
}

pub fn materialize_images_in_dir(
    images: &[ImageAttachment],
    temp_root: &Path,
) -> Result<MaterializedImages, String> {
    let mut materialized = MaterializedImages {
        file_paths: Vec::with_capacity(images.len()),
        temp_files: Vec::new(),
    };

    for img in images {
        match img {
            ImageAttachment::LocalPath { path, .. } => {
                if !path.exists() {
                    return Err(format!(
                        "Attached image file not found: '{}'",
                        path.display()
                    ));
                }
                materialized
                    .file_paths
                    .push(path.to_string_lossy().into_owned());
            }
            ImageAttachment::Base64 { data, mime_type } => {
                std::fs::create_dir_all(temp_root).map_err(|e| {
                    format!(
                        "Failed to create temp upload dir '{}': {}",
                        temp_root.display(),
                        e
                    )
                })?;
                let bytes = decode_base64(data)?;
                if bytes.is_empty() {
                    return Err("Attached base64 image decoded to 0 bytes".to_string());
                }
                let ext = extension_for_mime(mime_type);
                let out_path = temp_root.join(format!("upload-{}.{}", Uuid::new_v4(), ext));
                std::fs::write(&out_path, &bytes).map_err(|e| {
                    format!(
                        "Failed to write temp image '{}': {}",
                        out_path.display(),
                        e
                    )
                })?;
                // Push immediately so Drop cleans up earlier temp files if any subsequent image fails
                materialized
                    .file_paths
                    .push(out_path.to_string_lossy().into_owned());
                materialized.temp_files.push(out_path);
            }
        }
    }

    Ok(materialized)
}

/// Per-session active turn cancellation registry keyed by turn token (`Uuid`).
/// Ensures an older cancelled turn finishing cleanup never clobbers a newer active turn's cancel handle.
#[derive(Debug, Default)]
pub struct ActiveCancelRegistry {
    entries: HashMap<String, (Uuid, watch::Sender<bool>)>,
}

impl ActiveCancelRegistry {
    pub fn register(&mut self, session_id: &str) -> (Uuid, watch::Receiver<bool>) {
        let token = Uuid::new_v4();
        let (tx, rx) = watch::channel(false);
        if let Some((_, prev_tx)) = self.entries.insert(session_id.to_string(), (token, tx)) {
            let _ = prev_tx.send(true);
        }
        (token, rx)
    }

    pub fn cancel(&self, session_id: &str) -> bool {
        if let Some((_, tx)) = self.entries.get(session_id) {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        for (_, tx) in self.entries.values() {
            let _ = tx.send(true);
        }
    }

    pub fn unregister(&mut self, session_id: &str, token: Uuid) -> bool {
        if self.entries.get(session_id).map(|(t, _)| *t) == Some(token) {
            self.entries.remove(session_id);
            true
        } else {
            false
        }
    }

    pub fn is_active(&self, session_id: &str) -> bool {
        self.entries.contains_key(session_id)
    }
}

pub struct AcpServer {
    config: AppConfig,
    workspace_contexts: Option<WorkspaceContextsConfig>,
    orca_host_env: OrcaHostEnv,
    store: Arc<Mutex<SessionStore>>,
    web: Option<Arc<GeminiWebManager>>,
    active_cancels: Arc<Mutex<ActiveCancelRegistry>>,
    out_tx: mpsc::UnboundedSender<String>,
}

pub async fn run_acp_stdio(config: AppConfig) -> Result<(), String> {
    let store = SessionStore::new(&config.data_dir)?;
    let orca_host_env = OrcaHostEnv::from_process_env();
    let workspace_contexts = match WorkspaceContextsConfig::load_with_env_defaults(
        config.workspace_context_enabled,
        config.workspace_contexts_path.as_deref(),
        &config.data_dir,
        config.env_bridge_node.as_deref(),
        config.env_per_turn_prefix.as_deref(),
    ) {
        Ok(Some((cfg, source))) => {
            eprintln!(
                "[gemini-web-acp] loaded workspace context (default={}, rules={}) from {}",
                cfg.default.is_some(),
                cfg.rules.len(),
                source
            );
            Some(cfg)
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!(
                "[gemini-web-acp] warning: ignoring invalid workspace contexts config: {}",
                e
            );
            None
        }
    };
    let web = if config.mock {
        eprintln!(
            "[gemini-web-acp] starting ACP v1 stdio server in MOCK mode (delivery={}, default_model={}, default_session_mode={}, data_dir={})",
            config.delivery_mode.as_str(),
            config.default_model.as_str(),
            config.default_session_mode.as_str(),
            config.data_dir.display()
        );
        None
    } else {
        let loaded = SelectorsConfig::load(config.selectors_path.as_deref(), &config.data_dir)?;
        eprintln!(
            "[gemini-web-acp] starting ACP v1 stdio server (cdp={}, auto_launch={}, max_open_tabs={}, turn_timeout={}s, delivery={}, default_model={}, default_session_mode={}, selectors={}, data_dir={})",
            config.cdp_url,
            config.auto_launch,
            config.max_open_tabs,
            config.turn_timeout_secs,
            config.delivery_mode.as_str(),
            config.default_model.as_str(),
            config.default_session_mode.as_str(),
            loaded.source,
            config.data_dir.display()
        );
        Some(Arc::new(GeminiWebManager::new(
            config.cdp_url.clone(),
            config.data_dir.clone(),
            loaded.config,
            config.delivery_mode,
            config.auto_launch,
            config.turn_timeout_secs,
            config.max_open_tabs,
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
        workspace_contexts,
        orca_host_env,
        store: Arc::new(Mutex::new(store)),
        web,
        active_cancels: Arc::new(Mutex::new(ActiveCancelRegistry::default())),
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
        cancels.cancel_all();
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
                            "embeddedContext": true,
                            "image": true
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
            "initialized" | "notifications/initialized" => {}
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

                // Warm up / auto-launch dedicated Chrome in background when enabled (non-fatal if unreachable here)
                if let Some(web) = &self.web {
                    if self.config.auto_launch {
                        let web_bg = Arc::clone(web);
                        tokio::spawn(async move {
                            if let Err(e) = web_bg.ensure_cdp_ready().await {
                                eprintln!(
                                    "[gemini-web-acp] background auto-launch during session/new: {}",
                                    e
                                );
                            }
                        });
                    }
                }

                let created = {
                    let store = self.store.lock().await;
                    store.create_with_mode(
                        cwd,
                        self.config.default_model,
                        self.config.default_session_mode,
                    )
                };

                match created {
                    Ok(rec) => {
                        let res = json!({
                            "sessionId": rec.session_id,
                            "configOptions": build_config_options(rec.model, rec.session_mode)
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

                let updated = match config_id {
                    "model" => {
                        let model = match ModelChoice::parse(value) {
                            Ok(m) => m,
                            Err(e) => {
                                if let Some(req_id) = id {
                                    self.send_error(req_id, -32602, e, None);
                                }
                                return;
                            }
                        };
                        let store = self.store.lock().await;
                        match store.update(&session_id, |rec| rec.model = model) {
                            Ok(Some(rec)) => Ok(rec),
                            Ok(None) => Err(format!("Session '{}' not found", session_id)),
                            Err(e) => Err(e),
                        }
                    }
                    "session_mode" => {
                        let mode = match SessionMode::parse(value) {
                            Ok(m) => m,
                            Err(e) => {
                                if let Some(req_id) = id {
                                    self.send_error(req_id, -32602, e, None);
                                }
                                return;
                            }
                        };
                        let store = self.store.lock().await;
                        match store.update(&session_id, |rec| rec.session_mode = mode) {
                            Ok(Some(rec)) => Ok(rec),
                            Ok(None) => Err(format!("Session '{}' not found", session_id)),
                            Err(e) => Err(e),
                        }
                    }
                    _ => {
                        if let Some(req_id) = id {
                            self.send_error(
                                req_id,
                                -32602,
                                format!(
                                    "Unsupported configId '{}': expected 'model' or 'session_mode'",
                                    config_id
                                ),
                                None,
                            );
                        }
                        return;
                    }
                };

                match updated {
                    Ok(rec) => {
                        if let Some(req_id) = id {
                            self.send_result(
                                req_id,
                                json!({
                                    "configOptions": build_config_options(rec.model, rec.session_mode)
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
                                    "configOptions": build_config_options(rec.model, rec.session_mode)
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
                    cancels.cancel(session_id);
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
                let payload = extract_prompt_payload(params.get("prompt"));
                if payload.text.trim().is_empty() && payload.images.is_empty() {
                    self.send_error(req_id, -32602, "Empty prompt content".to_string(), None);
                    return;
                }

                let server = Arc::clone(self);
                tokio::spawn(async move {
                    server.handle_prompt(req_id, session_id, payload).await;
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
        payload: PromptPayload,
    ) {
        let session = {
            let store = self.store.lock().await;
            store.load(&session_id)
        };

        let rec = match session {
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

        // Only attempt first-turn injection if context wasn't already injected AND either:
        // - this is a brand-new session (empty history & no conversation_url), OR
        // - a previous Turn 1 skipped host-env injection (e.g. slash command) and explicitly deferred it.
        // Legacy pre-v0.3 resumed sessions (history non-empty or conversation_url set with context_deferred=false)
        // will NOT receive a surprise Turn-1 injection.
        let needs_first_turn_context = !rec.context_injected
            && (rec.context_deferred
                || (rec.history.is_empty() && rec.conversation_url.is_none()));
        let composed = match &self.workspace_contexts {
            Some(wc) => {
                let skills_index = if needs_first_turn_context {
                    wc.resolve_for_cwd(&rec.cwd)
                        .filter(|r| r.inject_skills_index)
                        .map(|r| {
                            discover_skills_with_bot(
                                Some(Path::new(&rec.cwd)),
                                r.bot_mode,
                                DEFAULT_MAX_SKILLS,
                            )
                        })
                } else {
                    None
                };
                wc.compose_prompt_with_skills(
                    &rec.cwd,
                    &payload.text,
                    needs_first_turn_context,
                    !payload.images.is_empty(),
                    &self.orca_host_env,
                    skills_index.as_ref(),
                )
            }
            None => crate::workspace_context::ComposedPrompt {
                effective_text: payload.text.clone(),
                injected_first_turn_context: false,
                injected_per_turn_prefix: false,
            },
        };
        let injected_first_turn_context = composed.injected_first_turn_context;
        let effective_text = composed.effective_text;

        let (turn_token, cancel_rx) = {
            let mut cancels = self.active_cancels.lock().await;
            cancels.register(&session_id)
        };

        let outcome = if self.config.mock {
            let mock_payload = PromptPayload {
                text: effective_text.clone(),
                images: payload.images.clone(),
            };
            self.run_mock_prompt(&rec.session_id, &mock_payload, rec.model, cancel_rx)
                .await
        } else if let Some(web) = &self.web {
            let materialized = if payload.images.is_empty() {
                None
            } else {
                match materialize_images(&payload.images) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        let mut cancels = self.active_cancels.lock().await;
                        cancels.unregister(&session_id, turn_token);
                        self.send_error(req_id, -32602, e, None);
                        return;
                    }
                }
            };
            let image_paths: Vec<String> = materialized
                .as_ref()
                .map(|m| m.file_paths.clone())
                .unwrap_or_default();

            let server_for_events = Arc::clone(self);
            let sid_for_events = rec.session_id.clone();
            let store_for_url = Arc::clone(&self.store);
            let sid_for_url = rec.session_id.clone();

            let res = web
                .run_prompt(
                    &rec.session_id,
                    &effective_text,
                    &image_paths,
                    rec.model,
                    rec.session_mode,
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
                            let _ = s.update(&sid, |r| {
                                r.conversation_url = Some(new_url);
                                if injected_first_turn_context {
                                    r.context_injected = true;
                                    r.context_deferred = false;
                                }
                            });
                        });
                    },
                )
                .await;
            drop(materialized);
            res
        } else {
            Err(GeminiError::Internal(
                "GeminiWebManager not initialized".to_string(),
            ))
        };

        {
            let mut cancels = self.active_cancels.lock().await;
            cancels.unregister(&session_id, turn_token);
        }

        let history_user = if payload.images.is_empty() {
            payload.text.clone()
        } else if payload.text.trim().is_empty() {
            format!("[Attached {} image(s)]", payload.images.len())
        } else {
            format!(
                "{}\n\n[Attached {} image(s)]",
                payload.text,
                payload.images.len()
            )
        };

        match outcome {
            Ok(result) => {
                {
                    let store = self.store.lock().await;
                    if let Err(e) = store.update(&session_id, |r| {
                        if injected_first_turn_context {
                            r.context_injected = true;
                            r.context_deferred = false;
                        } else if needs_first_turn_context {
                            r.context_deferred = true;
                        }
                        if let Some(url) = result.conversation_url.clone() {
                            r.conversation_url = Some(url);
                        }
                        r.history.push(TurnRecord {
                            user: history_user,
                            thoughts: result.thoughts,
                            assistant: result.full_markdown,
                            timestamp_secs: now_secs(),
                        });
                    }) {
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
                let active_cdp = if let Some(web) = &self.web {
                    web.current_cdp_url().await
                } else {
                    self.config.cdp_url.clone()
                };
                match crate::window_ctrl::show_chrome_windows(&active_cdp, &self.config.data_dir) {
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
                let active_cdp = if let Some(web) = &self.web {
                    web.current_cdp_url().await
                } else {
                    self.config.cdp_url.clone()
                };
                self.send_error(
                    req_id,
                    -32002,
                    msg,
                    Some(json!({ "kind": "cdp_unreachable", "cdpUrl": active_cdp })),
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
        payload: &PromptPayload,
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

        let image_note = if payload.images.is_empty() {
            String::new()
        } else {
            format!("Attached images: {}\n\n", payload.images.len())
        };

        let prompt_echo = if payload.text.contains('\n') {
            let fence = safe_backtick_fence(&payload.text);
            format!(
                "{}Received prompt:\n\n{}text\n{}\n{}\n\n",
                image_note, fence, payload.text, fence
            )
        } else {
            let summary_line: String = payload.text.chars().take(240).collect();
            format!(
                "{}Received prompt: `{}`\n\n",
                image_note,
                summary_line.replace('`', "'")
            )
        };

        let chunks = vec![
            format!("### Gemini Web Mock Response ({})\n\n", model.display_name()),
            prompt_echo,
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

/// Extract clean user prompt text (backward-compatible helper).
pub fn extract_prompt_text(prompt_val: Option<&Value>) -> String {
    extract_prompt_payload(prompt_val).text
}

/// Extract BOTH text and image attachments from ACP v1 `prompt` content blocks.
pub fn extract_prompt_payload(prompt_val: Option<&Value>) -> PromptPayload {
    let Some(val) = prompt_val else {
        return PromptPayload::default();
    };
    if let Some(s) = val.as_str() {
        return PromptPayload {
            text: s.to_string(),
            images: Vec::new(),
        };
    }
    let Some(blocks) = val.as_array() else {
        return PromptPayload::default();
    };

    let mut parts: Vec<String> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();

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
            "image" => {
                let raw_mime = block
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("image/png");
                if let Some(raw_data) = block.get("data").and_then(|v| v.as_str()) {
                    let (mime_type, clean_b64) = strip_data_uri(raw_data, raw_mime);
                    if !clean_b64.trim().is_empty() {
                        images.push(ImageAttachment::Base64 {
                            data: clean_b64.to_string(),
                            mime_type,
                        });
                    }
                } else if let Some(uri) = block.get("uri").and_then(|v| v.as_str()) {
                    if let Some(path) = file_uri_to_local_path(uri) {
                        images.push(ImageAttachment::LocalPath {
                            path,
                            mime_type: raw_mime.to_string(),
                        });
                    } else {
                        parts.push(format!("[Attached image: {}]", uri));
                    }
                }
            }
            "resource_link" => {
                let uri = block.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let mime = block.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
                if is_image_resource(mime, uri, name) {
                    if let Some(path) = file_uri_to_local_path(uri) {
                        let resolved_mime = if mime.starts_with("image/") {
                            mime.to_string()
                        } else {
                            guess_image_mime(&path).to_string()
                        };
                        images.push(ImageAttachment::LocalPath {
                            path,
                            mime_type: resolved_mime,
                        });
                        continue;
                    }
                }
                if !uri.is_empty() {
                    let display = format_resource_display(uri);
                    if !name.is_empty() && !display_ends_with_name(&display, name) {
                        parts.push(format!("[Referenced file: {} ({})]", name, display));
                    } else {
                        parts.push(format!("[Referenced file: {}]", display));
                    }
                } else if !name.is_empty() {
                    parts.push(format!("[Referenced file: {}]", name));
                }
            }
            "resource" => {
                if let Some(res) = block.get("resource") {
                    let uri = res.get("uri").and_then(|v| v.as_str()).unwrap_or("resource");
                    let mime = res.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(blob) = res.get("blob").and_then(|v| v.as_str()) {
                        if is_image_resource(mime, uri, "") {
                            let (resolved_mime, clean_b64) = strip_data_uri(
                                blob,
                                if mime.is_empty() { "image/png" } else { mime },
                            );
                            if !clean_b64.trim().is_empty() {
                                images.push(ImageAttachment::Base64 {
                                    data: clean_b64.to_string(),
                                    mime_type: resolved_mime,
                                });
                                continue;
                            }
                        }
                    }
                    if res.get("text").is_none() && is_image_resource(mime, uri, "") {
                        if let Some(path) = file_uri_to_local_path(uri) {
                            let resolved_mime = if mime.starts_with("image/") {
                                mime.to_string()
                            } else {
                                guess_image_mime(&path).to_string()
                            };
                            images.push(ImageAttachment::LocalPath {
                                path,
                                mime_type: resolved_mime,
                            });
                            continue;
                        }
                    }
                    let display = format_resource_display(uri);
                    if let Some(text) = res.get("text").and_then(|v| v.as_str()) {
                        let lang = mime_to_fence_lang(mime, &display);
                        let fence = safe_backtick_fence(text);
                        parts.push(format!(
                            "--- Context: {} ---\n{}{}\n{}\n{}",
                            display, fence, lang, text, fence
                        ));
                    } else {
                        parts.push(format!("[Embedded resource: {}]", display));
                    }
                }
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

    PromptPayload {
        text: parts.join("\n\n"),
        images,
    }
}

fn strip_data_uri<'a>(raw: &'a str, fallback_mime: &str) -> (String, &'a str) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("data:") {
        if let Some((meta, b64)) = rest.split_once(',') {
            let mime = meta
                .split(';')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_mime);
            return (mime.to_string(), b64.trim());
        }
    }
    (fallback_mime.to_string(), trimmed)
}

fn is_image_resource(mime: &str, uri: &str, name: &str) -> bool {
    if mime.to_ascii_lowercase().starts_with("image/") {
        return true;
    }
    let check_ext = |s: &str| {
        let lower = s.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp")
            || lower.ends_with(".gif")
            || lower.ends_with(".bmp")
    };
    check_ext(uri) || check_ext(name)
}

fn guess_image_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "image/png",
    }
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        _ => "png",
    }
}

pub fn file_uri_to_local_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("file:///") {
        let decoded = percent_decode(rest);
        // Windows drive letter path: file:///D:/foo/bar.png -> D:/foo/bar.png
        if decoded.len() >= 2 && decoded.as_bytes()[1] == b':' {
            return Some(PathBuf::from(decoded));
        }
        return Some(PathBuf::from(format!("/{}", decoded)));
    }
    if let Some(rest) = trimmed.strip_prefix("file://localhost/") {
        let decoded = percent_decode(rest);
        if decoded.len() >= 2 && decoded.as_bytes()[1] == b':' {
            return Some(PathBuf::from(decoded));
        }
        return Some(PathBuf::from(format!("/{}", decoded)));
    }
    // Windows UNC / WSL URI: file://<host>/<share>/... where host is non-empty and not localhost
    if let Some(rest) = trimmed.strip_prefix("file://") {
        if let Some((host, path_part)) = rest.split_once('/') {
            if !host.is_empty()
                && !host.eq_ignore_ascii_case("localhost")
                && !path_part.is_empty()
            {
                let decoded_host = percent_decode(host);
                let decoded_path = percent_decode(path_part).replace('/', "\\");
                return Some(PathBuf::from(format!(
                    "\\\\{}\\{}",
                    decoded_host, decoded_path
                )));
            }
        }
    }
    // Raw UNC path: \\server\share\... or \\wsl.localhost\Ubuntu\...
    if let Some(rest) = trimmed.strip_prefix("\\\\") {
        if let Some((host, share_and_rest)) = rest.split_once('\\') {
            if !host.is_empty() && !share_and_rest.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    // Also accept raw Windows drive path if passed directly
    if trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && (trimmed.as_bytes()[2] == b'\\' || trimmed.as_bytes()[2] == b'/')
    {
        return Some(PathBuf::from(trimmed));
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Pure-Rust standard/URL-safe base64 decoder (ignores ASCII whitespace, strictly validates padding).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;
    let mut finished_padded = false;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if finished_padded {
            return Err("Unexpected base64 data after padded quartet".to_string());
        }
        if b == b'=' {
            buf[count] = 0;
            count += 1;
            pad += 1;
            if pad > 2 {
                return Err("Invalid base64 padding (more than 2 '=' characters)".to_string());
            }
        } else {
            let v = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                other => return Err(format!("Invalid base64 byte: 0x{:02x}", other)),
            };
            if pad > 0 {
                return Err("Unexpected base64 character after padding".to_string());
            }
            buf[count] = v;
            count += 1;
        }

        if count == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if pad < 2 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
            }
            if pad == 0 {
                out.push((buf[2] << 6) | buf[3]);
            } else {
                finished_padded = true;
            }
            count = 0;
            pad = 0;
        }
    }

    if pad > 0 {
        return Err("Incomplete padded base64 quartet".to_string());
    }
    if count == 2 {
        out.push((buf[0] << 2) | (buf[1] >> 4));
    } else if count == 3 {
        out.push((buf[0] << 2) | (buf[1] >> 4));
        out.push((buf[1] << 4) | (buf[2] >> 2));
    } else if count == 1 {
        return Err("Invalid truncated base64 input".to_string());
    }

    Ok(out)
}

fn format_resource_display(uri: &str) -> String {
    let trimmed = uri.trim();
    let (base, frag) = match trimmed.split_once('#') {
        Some((b, f)) if !f.is_empty() => (b, Some(f)),
        _ => (trimmed, None),
    };
    if let Some(path) = file_uri_to_local_path(base) {
        let p = path.to_string_lossy().into_owned();
        if let Some(f) = frag {
            format!("{}#{}", p, f)
        } else {
            p
        }
    } else {
        trimmed.to_string()
    }
}

fn display_ends_with_name(display: &str, name: &str) -> bool {
    let base = display.split('#').next().unwrap_or(display);
    let file_part = base.rsplit(['/', '\\']).next().unwrap_or(base);
    file_part.eq_ignore_ascii_case(name.trim())
}

fn safe_backtick_fence(content: &str) -> String {
    let mut fence_len = 3usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            if run >= fence_len {
                fence_len = run + 1;
            }
        } else {
            run = 0;
        }
    }
    std::iter::repeat('`').take(fence_len).collect()
}

fn mime_to_fence_lang(mime: &str, uri: &str) -> &'static str {
    let lower_uri = uri
        .split(['?', '#'])
        .next()
        .unwrap_or(uri)
        .to_ascii_lowercase();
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
    } else if lower_uri.ends_with(".yaml") || lower_uri.ends_with(".yml") {
        "yaml"
    } else if lower_uri.ends_with(".ps1") {
        "powershell"
    } else if lower_uri.ends_with(".sh") || lower_uri.ends_with(".bash") {
        "bash"
    } else if lower_uri.ends_with(".sql") {
        "sql"
    } else if lower_uri.ends_with(".go") {
        "go"
    } else if lower_uri.ends_with(".md") || mime.contains("markdown") {
        "markdown"
    } else {
        ""
    }
}
