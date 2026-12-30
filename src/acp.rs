use crate::config::{build_config_options, AppConfig, DeliveryMode, ModelChoice, SessionMode};
use crate::delete_audit::{
    extract_title_preview, DeleteAuditLogger, DeleteAuditRecord, DeleteTrigger,
};
use crate::gemini_web::{
    extract_gemini_chat_id, DeleteConversationOutcome, GeminiError, GeminiWebManager,
};
use crate::sync_deletes::{
    confirm_session_presence_now, maybe_run_background_sync_deletes,
    DEFAULT_BACKGROUND_SYNC_INTERVAL_SECS,
};
use crate::selectors::SelectorsConfig;
use crate::session::{now_secs, SessionStore, TurnRecord};
use crate::skills_index::{discover_skills_with_bot, DEFAULT_MAX_SKILLS};
use crate::state_machine::{CaptureEvent, ConfirmationCard, PermissionDecision};
use crate::workspace_context::{
    augment_orca_tidy_up_prompt, is_orca_tidy_up_prompt, is_orca_tool_free_cwd,
    looks_like_orca_tidy_up_reply, normalize_orca_tidy_up_reply, OrcaHostEnv,
    ResolvedWorkspaceContext, WorkspaceContextsConfig,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use uuid::Uuid;

pub const PERM_OPTION_CONFIRM: &str = "confirm";
pub const PERM_OPTION_ALLOW_ALWAYS: &str = "allow_always";
pub const PERM_OPTION_CANCEL: &str = "cancel";
pub const PERM_OPTION_SHOW_CHROME: &str = "show_chrome";
/// Safety timeout (10 minutes) when awaiting a client response to `session/request_permission`.
pub const DEFAULT_PERMISSION_TIMEOUT_SECS: u64 = 600;

/// Standard JSON-RPC 2.0 Internal Error (used for timeouts and internal failures).
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;
/// ACP v1 reserved `AUTH_REQUIRED` error code (triggers Orca login/auth prompt).
pub const ACP_AUTH_REQUIRED_ERROR: i64 = -32000;
/// Custom JSON-RPC server error for Chrome CDP transport/connectivity failures.
pub const ACP_TRANSPORT_ERROR: i64 = -32002;

/// Maps a `GeminiError` (other than `Cancelled`, which resolves to `stopReason: "cancelled"`)
/// into `(code, message, data)` for ACP v1 JSON-RPC 2.0 error responses.
pub fn map_gemini_error_to_rpc(
    err: GeminiError,
    active_cdp_url: &str,
) -> Option<(i64, String, Option<Value>)> {
    match err {
        GeminiError::Cancelled => None,
        GeminiError::AuthRequired {
            message,
            url,
            reason,
        } => Some((
            ACP_AUTH_REQUIRED_ERROR,
            message,
            Some(json!({ "kind": "auth_required", "url": url, "reason": reason })),
        )),
        GeminiError::Transport(msg) => Some((
            ACP_TRANSPORT_ERROR,
            msg,
            Some(json!({ "kind": "cdp_unreachable", "cdpUrl": active_cdp_url })),
        )),
        GeminiError::Internal(msg) => Some((JSONRPC_INTERNAL_ERROR, msg, None)),
    }
}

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

    pub fn active_session_ids(&self) -> std::collections::HashSet<String> {
        self.entries.keys().cloned().collect()
    }
}

/// Canonicalizes a JSON-RPC `id` (string or number) into a stable HashMap key.
pub fn rpc_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{}", s)),
        Value::Number(n) => Some(format!("n:{}", n)),
        _ => None,
    }
}

/// Tracks outbound agent->client JSON-RPC requests awaiting client responses over stdin.
#[derive(Debug, Default)]
pub struct PendingResponseRegistry {
    pending: HashMap<String, oneshot::Sender<Result<Value, Value>>>,
}

impl PendingResponseRegistry {
    pub fn register(&mut self, id: &Value) -> Option<oneshot::Receiver<Result<Value, Value>>> {
        let key = rpc_id_key(id)?;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(key, tx);
        Some(rx)
    }

    pub fn resolve(&mut self, id: &Value, outcome: Result<Value, Value>) -> bool {
        let Some(key) = rpc_id_key(id) else {
            return false;
        };
        if let Some(tx) = self.pending.remove(&key) {
            let _ = tx.send(outcome);
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: &Value) -> bool {
        let Some(key) = rpc_id_key(id) else {
            return false;
        };
        self.pending.remove(&key).is_some()
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Parse Orca's ACP v1 `session/request_permission` response payload into `PermissionDecision`.
pub fn parse_permission_outcome(result: &Value) -> PermissionDecision {
    let Some(outcome_obj) = result.get("outcome").and_then(|v| v.as_object()) else {
        return PermissionDecision::Cancelled;
    };
    let outcome_kind = outcome_obj
        .get("outcome")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match outcome_kind {
        "selected" => match outcome_obj.get("optionId").and_then(|v| v.as_str()) {
            Some(PERM_OPTION_CONFIRM) => PermissionDecision::Confirm,
            Some(PERM_OPTION_ALLOW_ALWAYS) => PermissionDecision::AllowAlways,
            Some(PERM_OPTION_CANCEL) => PermissionDecision::Cancel,
            Some(PERM_OPTION_SHOW_CHROME) => PermissionDecision::ShowChrome,
            _ => PermissionDecision::Cancel,
        },
        "cancelled" => PermissionDecision::Cancelled,
        _ => PermissionDecision::Cancelled,
    }
}

pub fn infer_confirmation_tool_kind(card: &ConfirmationCard) -> &'static str {
    let combined = format!("{} {}", card.title, card.summary).to_lowercase();
    if combined.contains("delete") || combined.contains("remove") || combined.contains("删除") {
        "delete"
    } else if combined.contains("move") || combined.contains("rename") || combined.contains("移动") {
        "move"
    } else if combined.contains("edit")
        || combined.contains("write")
        || combined.contains("update")
        || combined.contains("document")
        || combined.contains("docs")
        || combined.contains("编辑")
        || combined.contains("写入")
        || combined.contains("更新")
        || combined.contains("修改")
    {
        "edit"
    } else if combined.contains("send")
        || combined.contains("email")
        || combined.contains("gmail")
        || combined.contains("run")
        || combined.contains("execute")
        || combined.contains("发送")
        || combined.contains("执行")
    {
        "execute"
    } else {
        "other"
    }
}

pub fn build_request_permission_params(
    session_id: &str,
    tool_call_id: &str,
    card: &ConfirmationCard,
) -> Value {
    let kind = infer_confirmation_tool_kind(card);
    let mut tool_call = json!({
        "toolCallId": tool_call_id,
        "title": card.title,
        "kind": kind,
        "status": "pending",
    });
    if !card.summary.is_empty() {
        tool_call["rawInput"] = json!({
            "title": card.title,
            "summary": card.summary,
        });
        tool_call["content"] = json!([
            {
                "type": "content",
                "content": {
                    "type": "text",
                    "text": card.summary,
                }
            }
        ]);
    }
    let options = if let Some(always_lbl) = card
        .allow_always_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let confirm_name = if card.confirm_label == "允许一次"
            || card.confirm_label.eq_ignore_ascii_case("allow once")
        {
            "允许一次 (Allow once)".to_string()
        } else if card.confirm_label.trim().is_empty() {
            "允许一次 (Allow once)".to_string()
        } else {
            card.confirm_label.clone()
        };
        let always_name = if always_lbl == "始终允许"
            || always_lbl.eq_ignore_ascii_case("always allow")
            || always_lbl.eq_ignore_ascii_case("allow always")
        {
            "始终允许 (Always allow)".to_string()
        } else {
            always_lbl.to_string()
        };
        let cancel_name = if card.cancel_label == "不允许"
            || card.cancel_label.eq_ignore_ascii_case("don't allow")
            || card.cancel_label.eq_ignore_ascii_case("do not allow")
            || card.cancel_label.eq_ignore_ascii_case("deny")
        {
            "不允许 (Don't allow)".to_string()
        } else {
            "取消 (Cancel)".to_string()
        };
        json!([
            {
                "optionId": PERM_OPTION_CONFIRM,
                "name": confirm_name,
                "kind": "allow_once"
            },
            {
                "optionId": PERM_OPTION_ALLOW_ALWAYS,
                "name": always_name,
                "kind": "allow_always"
            },
            {
                "optionId": PERM_OPTION_CANCEL,
                "name": cancel_name,
                "kind": "reject_once"
            },
            {
                "optionId": PERM_OPTION_SHOW_CHROME,
                "name": "呼出 Chrome 手动处理",
                "kind": "reject_once"
            }
        ])
    } else {
        json!([
            {
                "optionId": PERM_OPTION_CONFIRM,
                "name": "确认执行 (Confirm)",
                "kind": "allow_once"
            },
            {
                "optionId": PERM_OPTION_CANCEL,
                "name": "取消 (Cancel)",
                "kind": "reject_once"
            },
            {
                "optionId": PERM_OPTION_SHOW_CHROME,
                "name": "呼出 Chrome 手动处理",
                "kind": "reject_once"
            }
        ])
    };
    json!({
        "sessionId": session_id,
        "toolCall": tool_call,
        "options": options
    })
}

pub struct AcpServer {
    config: AppConfig,
    workspace_contexts: Option<WorkspaceContextsConfig>,
    orca_host_env: OrcaHostEnv,
    store: Arc<Mutex<SessionStore>>,
    web: Option<Arc<GeminiWebManager>>,
    active_cancels: Arc<Mutex<ActiveCancelRegistry>>,
    pending_responses: Arc<Mutex<PendingResponseRegistry>>,
    background_tasks: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    next_outbound_id: AtomicU64,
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
            "[gemini-web-acp] starting ACP v1 stdio server (cdp={}, auto_launch={}, max_open_tabs={}, turn_timeout={}s, turn_idle_timeout={}s, delivery={}, default_model={}, default_session_mode={}, selectors={}, data_dir={})",
            config.cdp_url,
            config.auto_launch,
            config.max_open_tabs,
            config.turn_timeout_secs,
            config.turn_idle_timeout_secs,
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
            config.turn_idle_timeout_secs,
            config.max_open_tabs,
        )))
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (writer_closed_tx, mut writer_closed_rx) = watch::channel(false);

    // Dedicated stdout writer task: guarantees strictly serialized newline-delimited JSON-RPC 2.0.
    // Signals `writer_closed_tx` on write/flush failure (e.g. BrokenPipe) so the stdin loop exits promptly.
    let mut writer_handle = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if let Err(e) = stdout.write_all(line.as_bytes()).await {
                eprintln!("[gemini-web-acp] stdout write error: {}", e);
                let _ = writer_closed_tx.send(true);
                break;
            }
            if let Err(e) = stdout.write_all(b"\n").await {
                eprintln!("[gemini-web-acp] stdout newline write error: {}", e);
                let _ = writer_closed_tx.send(true);
                break;
            }
            if let Err(e) = stdout.flush().await {
                eprintln!("[gemini-web-acp] stdout flush error: {}", e);
                let _ = writer_closed_tx.send(true);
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
        pending_responses: Arc::new(Mutex::new(PendingResponseRegistry::default())),
        background_tasks: Arc::new(Mutex::new(Vec::new())),
        next_outbound_id: AtomicU64::new(1),
        out_tx,
    });

    // Use a dedicated OS thread for blocking stdin reads instead of `tokio::io::stdin()`,
    // because Tokio's stdin uses `spawn_blocking` which cannot be cancelled on Windows
    // and would hang Tokio runtime shutdown if stdout breaks before stdin closes.
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::Builder::new()
        .name("acp-stdin-reader".to_string())
        .spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        if in_tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = in_tx.send(Err(e));
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("Failed to spawn stdin reader thread: {}", e))?;

    loop {
        let maybe_line = tokio::select! {
            biased;
            res = writer_closed_rx.changed() => {
                if res.is_err() || *writer_closed_rx.borrow() {
                    eprintln!("[gemini-web-acp] stdout writer closed; shutting down ACP server");
                    break;
                }
                continue;
            }
            item = in_rx.recv() => item,
        };

        let line = match maybe_line {
            Some(Ok(line)) => line,
            Some(Err(e)) => {
                eprintln!("[gemini-web-acp] stdin read error: {}", e);
                break;
            }
            None => break, // stdin EOF
        };

        let trimmed = line.trim_start_matches('\u{feff}').trim();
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

    // Cancel any in-flight tasks, abort tracked background tasks (releasing any cloned `out_tx`),
    // and unblock pending client requests on stdin EOF or broken stdout pipe.
    {
        let cancels = server.active_cancels.lock().await;
        cancels.cancel_all();
    }
    {
        let mut pending = server.pending_responses.lock().await;
        pending.clear();
    }
    {
        let mut tasks = server.background_tasks.lock().await;
        for handle in tasks.drain(..) {
            handle.abort();
        }
    }

    drop(server);

    const WRITER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1500);
    if tokio::time::timeout(WRITER_SHUTDOWN_TIMEOUT, &mut writer_handle)
        .await
        .is_err()
    {
        eprintln!(
            "[gemini-web-acp] stdout writer did not finish within {}ms; aborting writer task",
            WRITER_SHUTDOWN_TIMEOUT.as_millis()
        );
        writer_handle.abort();
    }
    Ok(())
}

impl AcpServer {
    async fn track_background_task(&self, handle: tokio::task::AbortHandle) {
        let mut tasks = self.background_tasks.lock().await;
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    async fn trigger_background_sync_deletes(&self) {
        if self.config.mock || !self.config.auto_sync_deletes {
            return;
        }
        let active_sids = {
            let cancels = self.active_cancels.lock().await;
            cancels.active_session_ids()
        };
        let cdp_url = if let Some(web) = &self.web {
            web.current_cdp_url().await
        } else {
            self.config.cdp_url.clone()
        };
        let selectors_path = self.config.selectors_path.clone();
        let data_dir = self.config.data_dir.clone();
        let handle = tokio::spawn(async move {
            maybe_run_background_sync_deletes(
                cdp_url,
                selectors_path,
                data_dir,
                DEFAULT_BACKGROUND_SYNC_INTERVAL_SECS,
                active_sids,
            )
            .await;
        });
        self.track_background_task(handle.abort_handle()).await;
    }

    async fn handle_message(self: &Arc<Self>, msg: Value) {
        let id = msg.get("id").cloned();
        let method = match msg.get("method").and_then(|m| m.as_str()) {
            Some(m) => m.to_string(),
            None => {
                // Bidirectional JSON-RPC 2.0 response from client (Orca) to an outbound request
                // (e.g. `session/request_permission`): has `id` + `result`/`error` and no `method`.
                let has_result = msg.get("result").is_some();
                let has_error = msg.get("error").is_some();
                if let Some(resp_id) = id {
                    if has_result || has_error {
                        let outcome = if let Some(err) = msg.get("error") {
                            Err(err.clone())
                        } else {
                            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let resolved = {
                            let mut pending = self.pending_responses.lock().await;
                            pending.resolve(&resp_id, outcome)
                        };
                        if !resolved {
                            eprintln!(
                                "[gemini-web-acp] ignored unsolicited/late JSON-RPC response for id={}",
                                resp_id
                            );
                        }
                        return;
                    }
                    self.send_error(
                        resp_id,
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
                        let handle = tokio::spawn(async move {
                            if let Err(e) = web_bg.ensure_cdp_ready().await {
                                eprintln!(
                                    "[gemini-web-acp] background auto-launch during session/new: {}",
                                    e
                                );
                            }
                        });
                        self.track_background_task(handle.abort_handle()).await;
                    }
                }

                // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
                // Orca `acp-tool-free` runs forbid tool calls and benefit from lightweight Chat mode.
                let initial_session_mode = if is_orca_tool_free_cwd(Path::new(&cwd)) {
                    SessionMode::Chat
                } else {
                    self.config.default_session_mode
                };

                let created = {
                    let store = self.store.lock().await;
                    store.create_with_mode_and_orca_id(
                        cwd,
                        self.config.default_model,
                        initial_session_mode,
                        self.orca_host_env.agent_session_id.clone(),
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
                        self.trigger_background_sync_deletes().await;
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
                    let loaded = store.load(&session_id);
                    if let Ok(Some(ref r)) = loaded {
                        if r.orca_session_id.is_none() {
                            if let Some(ref orca_id) = self.orca_host_env.agent_session_id {
                                let _ = store.update(&session_id, |rec| {
                                    if rec.orca_session_id.is_none() {
                                        rec.orca_session_id = Some(orca_id.clone());
                                    }
                                });
                            }
                        }
                    }
                    loaded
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
                                let assistant_md =
                                    crate::markdown::unwrap_google_links_in_markdown(
                                        &turn.assistant,
                                    );
                                self.send_session_update(
                                    &rec.session_id,
                                    "agent_message_chunk",
                                    &assistant_md,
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
            "session/delete" => {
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
                self.handle_session_delete(id, session_id).await;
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
                let handle = tokio::spawn(async move {
                    server.handle_prompt(req_id, session_id, payload).await;
                });
                self.track_background_task(handle.abort_handle()).await;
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

    async fn handle_session_delete(
        self: &Arc<Self>,
        req_id: Option<Value>,
        session_id: String,
    ) {
        // Cancel any in-flight turn for this session first
        {
            let cancels = self.active_cancels.lock().await;
            cancels.cancel(&session_id);
        }

        let web_for_del = self.web.clone();
        let web_for_close = self.web.clone();
        execute_acp_session_delete_with_deleter(
            &self.store,
            &self.config.data_dir,
            &session_id,
            self.config.mock,
            move |sid, url| {
                let web = web_for_del.clone();
                async move {
                    match web {
                        Some(w) => w
                            .delete_conversation(&sid, &url)
                            .await
                            .map_err(|e| e.to_string()),
                        None => Err("GeminiWebManager not initialized".to_string()),
                    }
                }
            },
            move |sid, cid| {
                let web = web_for_close.clone();
                async move {
                    if let Some(w) = web {
                        let _ = w.close_managed_tabs_for_session(&sid, cid.as_deref()).await;
                    }
                }
            },
        )
        .await;

        if let Some(id) = req_id {
            self.send_result(id, json!({}));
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

        // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
        let is_tool_free = is_orca_tool_free_cwd(Path::new(&rec.cwd));
        // Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
        let is_tidy_up_prompt = is_orca_tidy_up_prompt(&payload.text);
        let buffer_for_tidy_up = is_tidy_up_prompt || is_tool_free;

        // Only attempt first-turn injection if context wasn't already injected AND either:
        // - this is a brand-new session (empty history & no conversation_url), OR
        // - a previous Turn 1 skipped host-env injection (e.g. slash command) and explicitly deferred it.
        // Legacy pre-v0.3 resumed sessions (history non-empty or conversation_url set with context_deferred=false)
        // will NOT receive a surprise Turn-1 injection.
        // Always skip host-env/Bridge injection for `acp-tool-free` and Orca Tidy-up runs.
        let needs_first_turn_context = !is_tool_free
            && !is_tidy_up_prompt
            && !rec.context_injected
            && (rec.context_deferred
                || (rec.history.is_empty() && rec.conversation_url.is_none()));
        let composed = if is_tool_free || is_tidy_up_prompt {
            // Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
            let effective_text = if is_tidy_up_prompt {
                augment_orca_tidy_up_prompt(&payload.text)
            } else {
                payload.text.clone()
            };
            crate::workspace_context::ComposedPrompt {
                effective_text,
                injected_first_turn_context: false,
                injected_per_turn_prefix: false,
            }
        } else {
            match &self.workspace_contexts {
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
                None => {
                    if self.config.workspace_context_enabled {
                        if let Some(resolved) = ResolvedWorkspaceContext::gemini_md_only(&rec.cwd) {
                            resolved.compose_prompt_with_skills(
                                &payload.text,
                                needs_first_turn_context,
                                !payload.images.is_empty(),
                                &self.orca_host_env,
                                None,
                            )
                        } else {
                            crate::workspace_context::ComposedPrompt {
                                effective_text: payload.text.clone(),
                                injected_first_turn_context: false,
                                injected_per_turn_prefix: false,
                            }
                        }
                    } else {
                        crate::workspace_context::ComposedPrompt {
                            effective_text: payload.text.clone(),
                            injected_first_turn_context: false,
                            injected_per_turn_prefix: false,
                        }
                    }
                }
            }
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
            self.run_mock_prompt(
                &rec.session_id,
                &mock_payload,
                rec.model,
                is_tool_free,
                is_tidy_up_prompt,
                buffer_for_tidy_up,
                cancel_rx,
            )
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
            let server_for_perm = Arc::clone(self);
            let sid_for_perm = rec.session_id.clone();
            let active_tool_calls: Arc<Mutex<Vec<(String, String)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let active_tool_calls_for_perm = Arc::clone(&active_tool_calls);

            // Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
            // Buffer Tidy-up / `acp-tool-free` turns in Final mode so marker normalization runs once
            // on the complete reply with zero streaming chunk-boundary races.
            let effective_delivery_mode = if buffer_for_tidy_up {
                DeliveryMode::Final
            } else {
                self.config.delivery_mode
            };

            let res = web
                .run_prompt_with_delivery_mode(
                    &rec.session_id,
                    &effective_text,
                    &image_paths,
                    rec.model,
                    rec.session_mode,
                    rec.conversation_url.as_deref(),
                    effective_delivery_mode,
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
                            if !buffer_for_tidy_up {
                                server_for_events.send_session_update(
                                    &sid_for_events,
                                    "agent_message_chunk",
                                    &text,
                                );
                            }
                        }
                        CaptureEvent::MediaAttachment {
                            id,
                            title,
                            mime_type,
                            base64_data,
                        } => {
                            // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
                            if is_tool_free {
                                eprintln!(
                                    "[gemini-web-acp] suppressing MediaAttachment tool_call '{}' in acp-tool-free session '{}'",
                                    id, sid_for_events
                                );
                            } else {
                                server_for_events.send_media_attachment(
                                    &sid_for_events,
                                    &id,
                                    &title,
                                    &mime_type,
                                    &base64_data,
                                );
                            }
                        }
                    },
                    move |new_url| {
                        let store = Arc::clone(&store_for_url);
                        let sid = sid_for_url.clone();
                        tokio::spawn(async move {
                            let updated = {
                                let s = store.lock().await;
                                s.update(&sid, |r| {
                                    r.conversation_url = Some(new_url);
                                    if injected_first_turn_context {
                                        r.context_injected = true;
                                        r.context_deferred = false;
                                    }
                                })
                                .ok()
                                .flatten()
                            };
                            if let Some(rec) = updated {
                                if !rec.orca_confirmed_present {
                                    if let Some(orca_id) = rec
                                        .orca_session_id
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                    {
                                        let store_clone = {
                                            let s = store.lock().await;
                                            s.clone()
                                        };
                                        let sid_confirm = rec.session_id.clone();
                                        let _ = tokio::task::spawn_blocking(move || {
                                            confirm_session_presence_now(
                                                &store_clone,
                                                &sid_confirm,
                                                &orca_id,
                                                None,
                                            );
                                        })
                                        .await;
                                    }
                                }
                            }
                        });
                    },
                    move |card, mut perm_cancel_rx| {
                        let srv = Arc::clone(&server_for_perm);
                        let sid = sid_for_perm.clone();
                        let active_calls = Arc::clone(&active_tool_calls_for_perm);
                        async move {
                            // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
                            // Never emit `tool_call` / `session/request_permission` inside `acp-tool-free`.
                            if is_tool_free {
                                eprintln!(
                                    "[gemini-web-acp] suppressing confirmation tool_call '{}' in acp-tool-free session '{}'",
                                    card.title, sid
                                );
                                return PermissionDecision::Cancel;
                            }
                            // Close any earlier in-progress confirmation tool call before opening a new one
                            {
                                let mut calls = active_calls.lock().await;
                                for (prev_id, prev_title) in calls.drain(..) {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &prev_id,
                                        &prev_title,
                                        "completed",
                                        None,
                                    );
                                }
                            }
                            let tool_call_id = format!("confirm-{}", Uuid::new_v4().simple());
                            srv.send_tool_call(&sid, &tool_call_id, &card);
                            let decision = srv
                                .send_request_permission(
                                    &sid,
                                    &tool_call_id,
                                    &card,
                                    &mut perm_cancel_rx,
                                )
                                .await;
                            match decision {
                                PermissionDecision::Confirm => {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &tool_call_id,
                                        &card.title,
                                        "in_progress",
                                        Some("已确认，等待 Gemini 网页端执行..."),
                                    );
                                    srv.send_session_update(
                                        &sid,
                                        "agent_thought_chunk",
                                        "已确认，等待 Gemini 网页端执行...\n",
                                    );
                                    let mut calls = active_calls.lock().await;
                                    calls.push((tool_call_id, card.title.clone()));
                                }
                                PermissionDecision::AllowAlways => {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &tool_call_id,
                                        &card.title,
                                        "in_progress",
                                        Some("已始终允许，等待 Gemini 网页端执行..."),
                                    );
                                    srv.send_session_update(
                                        &sid,
                                        "agent_thought_chunk",
                                        "已始终允许，等待 Gemini 网页端执行...\n",
                                    );
                                    let mut calls = active_calls.lock().await;
                                    calls.push((tool_call_id, card.title.clone()));
                                }
                                PermissionDecision::Cancel => {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &tool_call_id,
                                        &card.title,
                                        "failed",
                                        Some("已取消操作 (Cancel)"),
                                    );
                                }
                                PermissionDecision::Cancelled => {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &tool_call_id,
                                        &card.title,
                                        "failed",
                                        Some("已取消确认请求 (Cancelled)"),
                                    );
                                }
                                PermissionDecision::ShowChrome => {
                                    srv.send_tool_call_update(
                                        &sid,
                                        &tool_call_id,
                                        &card.title,
                                        "completed",
                                        Some(
                                            "已为你呼出 Chrome 窗口，请在网页端确认或取消该操作。",
                                        ),
                                    );
                                }
                            }
                            decision
                        }
                    },
                )
                .await;
            drop(materialized);
            {
                let final_status = if res.is_ok() { "completed" } else { "failed" };
                let mut calls = active_tool_calls.lock().await;
                for (tc_id, tc_title) in calls.drain(..) {
                    self.send_tool_call_update(
                        &rec.session_id,
                        &tc_id,
                        &tc_title,
                        final_status,
                        None,
                    );
                }
            }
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
            Ok(mut result) => {
                // Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
                let should_normalize_tidy_up = is_tidy_up_prompt
                    || (is_tool_free && looks_like_orca_tidy_up_reply(&result.full_markdown));
                if should_normalize_tidy_up {
                    result.full_markdown = normalize_orca_tidy_up_reply(&result.full_markdown);
                }
                if buffer_for_tidy_up && !result.full_markdown.is_empty() {
                    self.send_session_update(
                        &rec.session_id,
                        "agent_message_chunk",
                        &result.full_markdown,
                    );
                }

                let updated_rec = {
                    let store = self.store.lock().await;
                    match store.update(&session_id, |r| {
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
                        Ok(rec) => rec,
                        Err(e) => {
                            eprintln!("[gemini-web-acp] failed to save session history: {}", e);
                            None
                        }
                    }
                };

                // Fast, fail-open instant confirmation against Orca's SQLite DB so short-lived
                // sessions become eligible for delete sync right after their 15s grace window.
                if let Some(rec) = updated_rec {
                    let has_url = rec
                        .conversation_url
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|u| !u.is_empty());
                    let orca_id = rec
                        .orca_session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let explicit_orca_db = std::env::var("GEMINI_WEB_ACP_ORCA_DB")
                        .ok()
                        .filter(|s| !s.trim().is_empty());
                    let allow_check = !self.config.mock || explicit_orca_db.is_some();

                    if allow_check && has_url && !rec.orca_confirmed_present {
                        if let Some(oid) = orca_id {
                            let store_clone = {
                                let s = self.store.lock().await;
                                s.clone()
                            };
                            let sid_confirm = rec.session_id.clone();
                            let _ = tokio::time::timeout(
                                Duration::from_millis(1500),
                                tokio::task::spawn_blocking(move || {
                                    confirm_session_presence_now(
                                        &store_clone,
                                        &sid_confirm,
                                        &oid,
                                        None,
                                    );
                                }),
                            )
                            .await;
                        }
                    }
                }

                self.send_result(req_id, json!({ "stopReason": "end_turn" }));
                self.trigger_background_sync_deletes().await;
            }
            Err(GeminiError::Cancelled) => {
                self.send_result(req_id, json!({ "stopReason": "cancelled" }));
            }
            Err(err @ GeminiError::AuthRequired { .. }) => {
                let active_cdp = if let Some(web) = &self.web {
                    web.current_cdp_url().await
                } else {
                    self.config.cdp_url.clone()
                };
                if !self.config.mock {
                    match crate::window_ctrl::show_chrome_windows(&active_cdp, &self.config.data_dir) {
                        Ok(summary) => {
                            eprintln!(
                                "[gemini-web-acp] auth required ({}): auto-revealed {} dedicated Chrome window(s)",
                                ACP_AUTH_REQUIRED_ERROR,
                                summary.affected_windows
                            );
                        }
                        Err(e) => {
                            eprintln!(
                                "[gemini-web-acp] auth required ({}): could not auto-reveal Chrome window: {}",
                                ACP_AUTH_REQUIRED_ERROR,
                                e
                            );
                        }
                    }
                }
                if let Some((code, message, data)) = map_gemini_error_to_rpc(err, &active_cdp) {
                    self.send_error(req_id, code, message, data);
                }
            }
            Err(err @ GeminiError::Transport(_)) => {
                let active_cdp = if let Some(web) = &self.web {
                    web.current_cdp_url().await
                } else {
                    self.config.cdp_url.clone()
                };
                if let Some((code, message, data)) = map_gemini_error_to_rpc(err, &active_cdp) {
                    self.send_error(req_id, code, message, data);
                }
            }
            Err(err @ GeminiError::Internal(_)) => {
                if let Some((code, message, data)) =
                    map_gemini_error_to_rpc(err, &self.config.cdp_url)
                {
                    self.send_error(req_id, code, message, data);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_mock_prompt(
        &self,
        session_id: &str,
        payload: &PromptPayload,
        model: ModelChoice,
        is_tool_free: bool,
        is_tidy_up_prompt: bool,
        buffer_for_tidy_up: bool,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<crate::gemini_web::PromptRunResult, GeminiError> {
        let delay_ms: u64 = std::env::var("GEMINI_WEB_ACP_MOCK_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);

        if payload.text.contains("[mock-timeout]") {
            return Err(GeminiError::Internal(
                "Timed out after 600s with no new progress from Gemini Web".to_string(),
            ));
        }

        if payload.text.contains("[mock-auth-required]") {
            return Err(crate::gemini_web::auth_required_error(
                "https://accounts.google.com/v3/signin",
                "Redirected to authentication URL: accounts.google.com",
            ));
        }

        let trigger_mock_confirm_3btn = payload.text.contains("[mock-confirm-3btn]");
        let trigger_mock_confirm = trigger_mock_confirm_3btn
            || payload.text.contains("[mock-confirm]")
            || std::env::var("GEMINI_WEB_ACP_MOCK_CONFIRM")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);

        // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
        if trigger_mock_confirm && !is_tool_free {
            return self
                .run_mock_confirmation_prompt(
                    session_id,
                    model,
                    delay_ms,
                    trigger_mock_confirm_3btn,
                    cancel_rx,
                )
                .await;
        }

        if is_tidy_up_prompt {
            let thoughts = vec![format!(
                "Tidying memory with {}...",
                model.display_name()
            )];
            for step in &thoughts {
                if *cancel_rx.borrow() {
                    return Err(GeminiError::Cancelled);
                }
                self.send_session_update(
                    session_id,
                    "agent_thought_chunk",
                    &format!("{}\n", step),
                );
                if sleep_or_cancel(delay_ms, &mut cancel_rx).await {
                    return Err(GeminiError::Cancelled);
                }
            }
            let raw_markdown =
                "BEGIN MEMORY.md\n# Memory\n\n- 2026-12-28 Mock tidy-up entry. END MEMORY.md"
                    .to_string();
            let short_id: String = session_id.chars().take(8).collect();
            return Ok(crate::gemini_web::PromptRunResult {
                full_markdown: raw_markdown,
                thoughts,
                conversation_url: Some(format!("https://gemini.google.com/app/mock-{}", short_id)),
            });
        }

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

        if !buffer_for_tidy_up {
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
        }

        let short_id: String = session_id.chars().take(8).collect();
        Ok(crate::gemini_web::PromptRunResult {
            full_markdown,
            thoughts,
            conversation_url: Some(format!("https://gemini.google.com/app/mock-{}", short_id)),
        })
    }

    async fn run_mock_confirmation_prompt(
        &self,
        session_id: &str,
        model: ModelChoice,
        delay_ms: u64,
        three_button: bool,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<crate::gemini_web::PromptRunResult, GeminiError> {
        let mut thoughts = vec![format!(
            "Reviewing Google Docs edit plan with {}...",
            model.display_name()
        )];
        for step in &thoughts {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }
            self.send_session_update(session_id, "agent_thought_chunk", &format!("{}\n", step));
            if sleep_or_cancel(delay_ms, &mut cancel_rx).await {
                return Err(GeminiError::Cancelled);
            }
        }

        let plan_md = "### Suggested edits to shared document (changes attributed to you)\n\n1. 补充核心架构说明\n2. 新增第六节 Orca 接入指南";
        self.send_session_update(session_id, "agent_message_chunk", plan_md);

        let card = if three_button {
            ConfirmationCard::new(
                "Goofish Mcp",
                "要允许 Gemini 使用“**parse xianyu item**”吗？",
                "允许一次",
                "不允许",
                Some("confirmation-secondary-button-1".to_string()),
                Some("confirmation-secondary-button-0".to_string()),
            )
            .with_allow_always(
                Some("始终允许".to_string()),
                Some("confirmation-primary-button-0".to_string()),
            )
        } else {
            ConfirmationCard::new(
                "Suggested edits to shared document (changes attributed to you)",
                "Gemini 桥接自治模式标准化操作流程（SOP）\n1. 补充核心架构说明\n2. 新增第六节 Orca 接入指南",
                "Confirm",
                "Cancel",
                Some("confirmation-primary-button-0".to_string()),
                Some("confirmation-secondary-button-0".to_string()),
            )
        };
        let tool_call_id = format!("confirm-{}", Uuid::new_v4().simple());
        self.send_tool_call(session_id, &tool_call_id, &card);

        let decision = self
            .send_request_permission(session_id, &tool_call_id, &card, &mut cancel_rx)
            .await;

        let short_id: String = session_id.chars().take(8).collect();
        let mock_url = Some(format!("https://gemini.google.com/app/mock-{}", short_id));

        match decision {
            PermissionDecision::Confirm | PermissionDecision::AllowAlways => {
                let confirm_thought = if decision == PermissionDecision::AllowAlways {
                    "已始终允许，等待 Gemini 网页端执行..."
                } else {
                    "已确认，等待 Gemini 网页端执行..."
                };
                self.send_tool_call_update(
                    session_id,
                    &tool_call_id,
                    &card.title,
                    "in_progress",
                    Some(confirm_thought),
                );
                thoughts.push(confirm_thought.to_string());
                self.send_session_update(
                    session_id,
                    "agent_thought_chunk",
                    &format!("{}\n", confirm_thought),
                );
                if sleep_or_cancel(delay_ms, &mut cancel_rx).await {
                    self.send_tool_call_update(
                        session_id,
                        &tool_call_id,
                        &card.title,
                        "failed",
                        Some("已取消操作"),
                    );
                    return Err(GeminiError::Cancelled);
                }
                let post_md = "已完成 Google Docs 更新。";
                self.send_session_update(
                    session_id,
                    "agent_message_chunk",
                    &format!("\n\n{}", post_md),
                );
                self.send_tool_call_update(
                    session_id,
                    &tool_call_id,
                    &card.title,
                    "completed",
                    Some(post_md),
                );
                Ok(crate::gemini_web::PromptRunResult {
                    full_markdown: format!("{}\n\n{}", plan_md, post_md),
                    thoughts,
                    conversation_url: mock_url,
                })
            }
            PermissionDecision::Cancel => {
                self.send_tool_call_update(
                    session_id,
                    &tool_call_id,
                    &card.title,
                    "failed",
                    Some("已取消操作 (Cancel)"),
                );
                Ok(crate::gemini_web::PromptRunResult {
                    full_markdown: plan_md.to_string(),
                    thoughts,
                    conversation_url: mock_url,
                })
            }
            PermissionDecision::ShowChrome => {
                let note = "已为你呼出 Chrome 窗口，请在网页端确认或取消该操作。";
                self.send_tool_call_update(
                    session_id,
                    &tool_call_id,
                    &card.title,
                    "completed",
                    Some(note),
                );
                self.send_session_update(
                    session_id,
                    "agent_message_chunk",
                    &format!("\n\n{}", note),
                );
                Ok(crate::gemini_web::PromptRunResult {
                    full_markdown: format!("{}\n\n{}", plan_md, note),
                    thoughts,
                    conversation_url: mock_url,
                })
            }
            PermissionDecision::Cancelled => {
                self.send_tool_call_update(
                    session_id,
                    &tool_call_id,
                    &card.title,
                    "failed",
                    Some("已取消确认请求 (Cancelled)"),
                );
                Err(GeminiError::Cancelled)
            }
        }
    }

    pub async fn send_request_permission(
        &self,
        session_id: &str,
        tool_call_id: &str,
        card: &ConfirmationCard,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> PermissionDecision {
        self.send_request_permission_with_timeout(
            session_id,
            tool_call_id,
            card,
            cancel_rx,
            Duration::from_secs(DEFAULT_PERMISSION_TIMEOUT_SECS),
        )
        .await
    }

    pub async fn send_request_permission_with_timeout(
        &self,
        session_id: &str,
        tool_call_id: &str,
        card: &ConfirmationCard,
        cancel_rx: &mut watch::Receiver<bool>,
        timeout: Duration,
    ) -> PermissionDecision {
        if *cancel_rx.borrow() {
            return PermissionDecision::Cancelled;
        }

        let seq = self.next_outbound_id.fetch_add(1, Ordering::Relaxed);
        let req_id = Value::String(format!("perm-{}", seq));
        let rx = {
            let mut pending = self.pending_responses.lock().await;
            match pending.register(&req_id) {
                Some(rx) => rx,
                None => return PermissionDecision::Cancelled,
            }
        };

        let params = build_request_permission_params(session_id, tool_call_id, card);
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/request_permission",
            "params": params
        });
        let Ok(line) = serde_json::to_string(&req) else {
            let mut pending = self.pending_responses.lock().await;
            pending.remove(&req_id);
            return PermissionDecision::Cancelled;
        };
        if self.out_tx.send(line).is_err() {
            let mut pending = self.pending_responses.lock().await;
            pending.remove(&req_id);
            return PermissionDecision::Cancelled;
        }

        let wait_cancelled = async {
            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                if cancel_rx.changed().await.is_err() {
                    break;
                }
            }
        };

        let decision = tokio::select! {
            resp = rx => {
                match resp {
                    Ok(Ok(result)) => parse_permission_outcome(&result),
                    Ok(Err(err)) => {
                        eprintln!(
                            "[gemini-web-acp] session/request_permission returned JSON-RPC error: {}",
                            err
                        );
                        PermissionDecision::Cancelled
                    }
                    Err(_) => PermissionDecision::Cancelled,
                }
            }
            _ = wait_cancelled => {
                let mut pending = self.pending_responses.lock().await;
                pending.remove(&req_id);
                drop(pending);
                self.send_cancel_request(&req_id);
                PermissionDecision::Cancelled
            }
            _ = tokio::time::sleep(timeout) => {
                eprintln!(
                    "[gemini-web-acp] session/request_permission timed out after {}s for card '{}'",
                    timeout.as_secs(),
                    card.title
                );
                let mut pending = self.pending_responses.lock().await;
                pending.remove(&req_id);
                drop(pending);
                self.send_cancel_request(&req_id);
                PermissionDecision::Cancelled
            }
        };

        // Defensive cleanup in case rx resolved/dropped unexpectedly
        {
            let mut pending = self.pending_responses.lock().await;
            pending.remove(&req_id);
        }

        decision
    }

    fn send_cancel_request(&self, request_id: &Value) {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "$/cancel_request",
            "params": {
                "requestId": request_id
            }
        });
        if let Ok(line) = serde_json::to_string(&notif) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_tool_call(&self, session_id: &str, tool_call_id: &str, card: &ConfirmationCard) {
        let mut update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": card.title,
            "name": card.title,
            "kind": infer_confirmation_tool_kind(card),
            "status": "pending",
        });
        if !card.summary.is_empty() {
            update["rawInput"] = json!({
                "title": card.title,
                "summary": card.summary,
            });
        }
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        });
        if let Ok(line) = serde_json::to_string(&notif) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_tool_call_update(
        &self,
        session_id: &str,
        tool_call_id: &str,
        title: &str,
        status: &str,
        output_text: Option<&str>,
    ) {
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "title": title,
            "status": status,
        });
        if let Some(txt) = output_text {
            update["content"] = json!([
                {
                    "type": "content",
                    "content": {
                        "type": "text",
                        "text": txt
                    }
                }
            ]);
        }
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        });
        if let Ok(line) = serde_json::to_string(&notif) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_media_attachment(
        &self,
        session_id: &str,
        tool_call_id: &str,
        title: &str,
        mime_type: &str,
        base64_data: &str,
    ) {
        let start = build_media_attachment_tool_call_notification(session_id, tool_call_id, title);
        if let Ok(line) = serde_json::to_string(&start) {
            let _ = self.out_tx.send(line);
        }
        let finish = build_media_attachment_tool_call_update_notification(
            session_id,
            tool_call_id,
            mime_type,
            base64_data,
        );
        if let Ok(line) = serde_json::to_string(&finish) {
            let _ = self.out_tx.send(line);
        }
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

// Assumption: ORCA-A04 (see docs/ORCA_ASSUMPTIONS.md)
/// Build the initial ACP `session/update` `tool_call` notification for an oversized
/// animated image attachment (stored by Orca into `agent-session-attachments`).
pub fn build_media_attachment_tool_call_notification(
    session_id: &str,
    tool_call_id: &str,
    title: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": title,
                "kind": "fetch",
                "status": "in_progress"
            }
        }
    })
}

/// Build the completed ACP `session/update` `tool_call_update` notification carrying an
/// inline base64 image payload (enabling Orca Mobile's 10 MiB chunked attachment reader).
pub fn build_media_attachment_tool_call_update_notification(
    session_id: &str,
    tool_call_id: &str,
    mime_type: &str,
    base64_data: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "status": "completed",
                "content": [
                    {
                        "type": "content",
                        "content": {
                            "type": "image",
                            "data": base64_data,
                            "mimeType": mime_type
                        }
                    }
                ]
            }
        }
    })
}

/// Pure-Rust standard base64 encoder (RFC 4648 with `=` padding).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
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


/// Core ACP `session/delete` execution with injected remote deleter and tab closer,
/// ensuring persistent fail-open audit logging (`sync-deletes.jsonl`) for real deletes.
pub async fn execute_acp_session_delete_with_deleter<F, Fut, C, CFut>(
    store: &Arc<Mutex<SessionStore>>,
    data_dir: &Path,
    session_id: &str,
    mock: bool,
    mut remote_deleter: F,
    mut close_tabs: C,
) where
    F: FnMut(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<DeleteConversationOutcome, String>>,
    C: FnMut(String, Option<String>) -> CFut,
    CFut: std::future::Future<Output = ()>,
{
    let loaded = {
        let store = store.lock().await;
        store.load(session_id)
    };

    let mut preserve_local_mapping_for_retry = false;
    let mut mark_confirmed_present = false;
    let mut audit_record: Option<DeleteAuditRecord> = None;

    match loaded {
        Ok(Some(rec)) => {
            let chat_id = rec
                .conversation_url
                .as_deref()
                .and_then(extract_gemini_chat_id);
            let title_preview = extract_title_preview(&rec);
            let mut audit_outcome: Option<(&'static str, Option<String>)> = None;

            if !mock {
                if let (Some(url), Some(_)) = (rec.conversation_url.as_deref(), chat_id.as_deref()) {
                    match remote_deleter(session_id.to_string(), url.to_string()).await {
                        Ok(outcome) => {
                            eprintln!(
                                "[gemini-web-acp] session/delete '{}': Gemini Web chat {:?} ({})",
                                session_id, outcome, url
                            );
                            let outcome_str = match outcome {
                                DeleteConversationOutcome::Deleted => "deleted",
                                DeleteConversationOutcome::NotFoundInSidebar => {
                                    "not_found_in_sidebar"
                                }
                            };
                            audit_outcome = Some((outcome_str, None));
                        }
                        Err(e) => {
                            eprintln!(
                                "[gemini-web-acp] warning: session/delete '{}' failed deleting Gemini Web chat ({}): {}; preserving local session mapping for retry/sync-deletes",
                                session_id, url, e
                            );
                            preserve_local_mapping_for_retry = true;
                            if rec.orca_session_id.is_some() && !rec.orca_confirmed_present {
                                mark_confirmed_present = true;
                            }
                            close_tabs(session_id.to_string(), chat_id.clone()).await;
                            audit_outcome = Some(("failed", Some(e)));
                        }
                    }
                } else {
                    close_tabs(session_id.to_string(), None).await;
                    audit_outcome = Some(("local_only", None));
                }
            }

            if preserve_local_mapping_for_retry {
                if mark_confirmed_present {
                    let store = store.lock().await;
                    let _ = store.update(session_id, |r| {
                        r.orca_confirmed_present = true;
                    });
                }
            } else {
                let store = store.lock().await;
                if let Err(e) = store.delete(session_id) {
                    eprintln!(
                        "[gemini-web-acp] warning: session/delete '{}' failed removing from sessions.json: {}",
                        session_id, e
                    );
                    if let Some((ref mut outcome_str, ref mut err_opt)) = audit_outcome {
                        if *outcome_str == "local_only" {
                            *outcome_str = "failed";
                            *err_opt = Some(e);
                        } else if err_opt.is_none() {
                            *err_opt = Some(format!("failed removing local session: {}", e));
                        }
                    }
                }
            }

            if !mock {
                if let Some((outcome_str, error)) = audit_outcome {
                    audit_record = Some(DeleteAuditRecord::new_delete(
                        now_secs(),
                        DeleteTrigger::AcpSessionDelete,
                        outcome_str,
                        rec.session_id,
                        rec.orca_session_id,
                        chat_id,
                        rec.conversation_url,
                        title_preview,
                        error,
                    ));
                }
            }
        }
        Ok(None) => {
            let store = store.lock().await;
            if let Err(e) = store.delete(session_id) {
                eprintln!(
                    "[gemini-web-acp] warning: session/delete '{}' failed removing from sessions.json: {}",
                    session_id, e
                );
            }
        }
        Err(load_err) => {
            eprintln!(
                "[gemini-web-acp] warning: session/delete '{}' failed loading from sessions.json: {}",
                session_id, load_err
            );
            let store = store.lock().await;
            let _ = store.delete(session_id);
            if !mock {
                audit_record = Some(DeleteAuditRecord::new_delete(
                    now_secs(),
                    DeleteTrigger::AcpSessionDelete,
                    "failed",
                    session_id.to_string(),
                    None,
                    None,
                    None,
                    None,
                    Some(load_err),
                ));
            }
        }
    }

    if let Some(record) = audit_record {
        DeleteAuditLogger::new(data_dir).append_record(&record);
    }
}

#[cfg(test)]
mod v081_permission_tests {
    use super::*;
    use tempfile::TempDir;

    fn test_server(tmp: &TempDir) -> (AcpServer, mpsc::UnboundedReceiver<String>) {
        let config = AppConfig {
            cdp_url: "http://127.0.0.1:9223".to_string(),
            delivery_mode: DeliveryMode::Stream,
            default_model: ModelChoice::Neon,
            default_session_mode: SessionMode::Task,
            selectors_path: None,
            workspace_contexts_path: None,
            workspace_context_enabled: false,
            env_bridge_node: None,
            env_per_turn_prefix: None,
            data_dir: tmp.path().to_path_buf(),
            mock: true,
            auto_launch: false,
            turn_timeout_secs: 60,
            turn_idle_timeout_secs: 60,
            max_open_tabs: 6,
            auto_sync_deletes: false,
        };
        let store = SessionStore::new(&config.data_dir).expect("temp session store");
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let srv = AcpServer {
            config,
            workspace_contexts: None,
            orca_host_env: OrcaHostEnv::default(),
            store: Arc::new(Mutex::new(store)),
            web: None,
            active_cancels: Arc::new(Mutex::new(ActiveCancelRegistry::default())),
            pending_responses: Arc::new(Mutex::new(PendingResponseRegistry::default())),
            background_tasks: Arc::new(Mutex::new(Vec::new())),
            next_outbound_id: AtomicU64::new(1),
            out_tx,
        };
        (srv, out_rx)
    }

    fn sample_card() -> ConfirmationCard {
        ConfirmationCard {
            fingerprint: "fp-timeout-test".to_string(),
            title: "Run command".to_string(),
            summary: "echo hello".to_string(),
            confirm_label: "Confirm".to_string(),
            cancel_label: "Cancel".to_string(),
            allow_always_label: None,
            confirm_test_id: Some("confirm-btn".to_string()),
            cancel_test_id: Some("cancel-btn".to_string()),
            allow_always_test_id: None,
            card_index: None,
        }
    }

    #[tokio::test]
    async fn send_request_permission_times_out_and_cancels() {
        let tmp = TempDir::new().expect("tempdir");
        let (srv, mut out_rx) = test_server(&tmp);
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);

        let decision = srv
            .send_request_permission_with_timeout(
                "sess-1",
                "tc-1",
                &sample_card(),
                &mut cancel_rx,
                Duration::from_millis(40),
            )
            .await;

        assert_eq!(decision, PermissionDecision::Cancelled);

        let req_line = out_rx.recv().await.expect("permission request sent");
        let req_json: Value = serde_json::from_str(&req_line).expect("valid json");
        assert_eq!(req_json["method"], "session/request_permission");
        let req_id = req_json["id"].clone();

        let cancel_line = out_rx.recv().await.expect("cancel request sent on timeout");
        let cancel_json: Value = serde_json::from_str(&cancel_line).expect("valid json");
        assert_eq!(cancel_json["method"], "$/cancel_request");
        assert_eq!(cancel_json["params"]["requestId"], req_id);
    }

    #[tokio::test]
    async fn send_request_permission_ignores_false_cancel_change_and_accepts_confirm() {
        let tmp = TempDir::new().expect("tempdir");
        let (srv, mut out_rx) = test_server(&tmp);
        let srv = Arc::new(srv);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        let srv_clone = Arc::clone(&srv);
        let handle = tokio::spawn(async move {
            srv_clone
                .send_request_permission_with_timeout(
                    "sess-2",
                    "tc-2",
                    &sample_card(),
                    &mut cancel_rx,
                    Duration::from_secs(5),
                )
                .await
        });

        let req_line = out_rx.recv().await.expect("permission request sent");
        let req_json: Value = serde_json::from_str(&req_line).expect("valid json");
        let req_id = req_json["id"].clone();

        // Send a spurious `false` update on cancel_rx — must NOT cancel!
        cancel_tx.send(false).expect("send false");
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Now deliver a real Confirm response from the client
        {
            let mut pending = srv.pending_responses.lock().await;
            let resolved = pending.resolve(
                &req_id,
                Ok(json!({
                    "outcome": {
                        "outcome": "selected",
                        "optionId": PERM_OPTION_CONFIRM
                    }
                })),
            );
            assert!(resolved, "pending permission request should still be active");
        }

        let decision = handle.await.expect("task join");
        assert_eq!(decision, PermissionDecision::Confirm);
    }
}
