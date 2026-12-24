use crate::cdp::{parse_http_host_port, CdpClient, CdpConnection};
use crate::cli::{DoctorArgs, LaunchChromeArgs};
use crate::config::{DeliveryMode, ModelChoice, GEMINI_APP_URL};
use crate::selectors::SelectorsConfig;
use crate::state_machine::{CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex};

#[derive(Debug)]
pub enum GeminiError {
    AuthRequired {
        message: String,
        url: String,
        reason: String,
    },
    Cancelled,
    Transport(String),
    Internal(String),
}

impl std::fmt::Display for GeminiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GeminiError::AuthRequired { message, .. } => write!(f, "{}", message),
            GeminiError::Cancelled => write!(f, "Cancelled"),
            GeminiError::Transport(e) => write!(f, "{}", e),
            GeminiError::Internal(e) => write!(f, "{}", e),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PromptRunResult {
    pub full_markdown: String,
    pub thoughts: Vec<String>,
    pub conversation_url: Option<String>,
}

pub struct GeminiWebManager {
    cdp: CdpClient,
    selectors: SelectorsConfig,
    delivery_mode: DeliveryMode,
    session_tabs: Arc<Mutex<HashMap<String, String>>>,
}

impl GeminiWebManager {
    pub fn new(cdp_url: String, selectors: SelectorsConfig, delivery_mode: DeliveryMode) -> Self {
        Self {
            cdp: CdpClient::new(cdp_url),
            selectors,
            delivery_mode,
            session_tabs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn run_prompt<F, U>(
        &self,
        session_id: &str,
        prompt_text: &str,
        model: ModelChoice,
        existing_conversation_url: Option<&str>,
        mut cancel_rx: watch::Receiver<bool>,
        mut on_event: F,
        mut on_conversation_url: U,
    ) -> Result<PromptRunResult, GeminiError>
    where
        F: FnMut(CaptureEvent),
        U: FnMut(String),
    {
        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }

        let target_url = existing_conversation_url.unwrap_or(GEMINI_APP_URL);
        let (_target_id, mut conn) = self
            .ensure_session_tab(session_id, target_url, &mut cancel_rx)
            .await?;

        self.wait_for_ready_or_auth(&mut conn, &mut cancel_rx)
            .await?;

        // Best-effort model selection
        self.best_effort_select_model(&mut conn, model).await;

        // Snapshot baseline turn/response counts so we strictly track only the newly submitted turn
        let baseline = self
            .read_baseline_counts(&mut conn)
            .await
            .map_err(GeminiError::Transport)?;

        // Submit prompt
        self.submit_prompt(&mut conn, prompt_text).await?;

        // Poll two-phase DOM state machine
        let mut machine = ResponseCaptureMachine::new(self.delivery_mode);
        let mut captured_url = existing_conversation_url.map(|s| s.to_string());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);

        loop {
            if *cancel_rx.borrow() {
                let _ = self.click_stop_button(&mut conn).await;
                return Err(GeminiError::Cancelled);
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(GeminiError::Internal(
                    "Timed out waiting for Gemini Web response".to_string(),
                ));
            }

            let snapshot = self
                .capture_dom_snapshot(&mut conn, baseline)
                .await
                .map_err(GeminiError::Transport)?;

            // Capture redirected conversation URL (/app/<chat_id>)
            if is_conversation_url(&snapshot.url) && captured_url.as_deref() != Some(&snapshot.url)
            {
                captured_url = Some(snapshot.url.clone());
                on_conversation_url(snapshot.url.clone());
            }

            match machine.step(&snapshot) {
                StepOutcome::AuthRequired(reason) => {
                    return Err(auth_required_error(&snapshot.url, &reason));
                }
                StepOutcome::Continue(events) => {
                    for ev in events {
                        on_event(ev);
                    }
                }
                StepOutcome::Done {
                    events,
                    full_markdown,
                    thoughts,
                } => {
                    for ev in events {
                        on_event(ev);
                    }
                    return Ok(PromptRunResult {
                        full_markdown,
                        thoughts,
                        conversation_url: captured_url,
                    });
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                res = cancel_rx.changed() => {
                    if res.is_ok() && *cancel_rx.borrow() {
                        let _ = self.click_stop_button(&mut conn).await;
                        return Err(GeminiError::Cancelled);
                    }
                }
            }
        }
    }

    async fn ensure_session_tab(
        &self,
        session_id: &str,
        target_url: &str,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(String, CdpConnection), GeminiError> {
        let targets = self
            .cdp
            .list_targets()
            .await
            .map_err(GeminiError::Transport)?;

        let existing_id = {
            let map = self.session_tabs.lock().await;
            map.get(session_id).cloned()
        };

        if let Some(tid) = existing_id {
            if let Some(target) = targets.iter().find(|t| t.id == tid && t.target_type == "page") {
                let mut conn = self
                    .cdp
                    .connect_to_target(&tid)
                    .await
                    .map_err(GeminiError::Transport)?;
                // Navigate if caller explicitly wants a different saved conversation URL
                if is_conversation_url(target_url) && !target.url.starts_with(target_url) {
                    conn.navigate(target_url)
                        .await
                        .map_err(GeminiError::Transport)?;
                } else if !target.url.contains("gemini.google.com") {
                    conn.navigate(target_url)
                        .await
                        .map_err(GeminiError::Transport)?;
                }
                return Ok((tid, conn));
            }
        }

        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }

        let tid = self
            .cdp
            .create_tab(target_url)
            .await
            .map_err(GeminiError::Transport)?;
        {
            let mut map = self.session_tabs.lock().await;
            map.insert(session_id.to_string(), tid.clone());
        }
        let conn = self
            .cdp
            .connect_to_target(&tid)
            .await
            .map_err(GeminiError::Transport)?;
        Ok((tid, conn))
    }

    async fn wait_for_ready_or_auth(
        &self,
        conn: &mut CdpConnection,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), GeminiError> {
        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);

        loop {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }

            let expr = format!(
                r#"(() => {{
                    const cfg = {cfg};
                    const url = window.location.href || '';
                    const ready = document.readyState || 'loading';
                    const findFirst = (list) => {{
                        for (const s of list || []) {{
                            try {{
                                const el = document.querySelector(s);
                                if (el) return el;
                            }} catch (_) {{}}
                        }}
                        return null;
                    }};
                    const hasPrompt = !!findFirst(cfg.prompt_input);
                    let authReason = null;
                    for (const pat of cfg.auth_url_patterns || []) {{
                        if (url.toLowerCase().includes(pat.toLowerCase())) {{
                            authReason = 'Redirected to authentication URL: ' + pat;
                            break;
                        }}
                    }}
                    if (!authReason && !hasPrompt) {{
                        const authEl = findFirst(cfg.auth_dom_selectors);
                        if (authEl) {{
                            authReason = 'Sign-in or verification element detected';
                        }} else {{
                            const bodyText = (document.body && document.body.innerText) ? document.body.innerText : '';
                            for (const m of cfg.auth_text_markers || []) {{
                                if (bodyText.toLowerCase().includes(m.toLowerCase())) {{
                                    authReason = 'Verification or sign-in prompt detected: ' + m;
                                    break;
                                }}
                            }}
                        }}
                    }}
                    return {{ url, ready, hasPrompt, authReason }};
                }})()"#,
                cfg = selectors_json
            );

            if let Ok(val) = conn.evaluate_json(&expr).await {
                let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let has_prompt = val
                    .get("hasPrompt")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(reason) = val.get("authReason").and_then(|v| v.as_str()) {
                    return Err(auth_required_error(url, reason));
                }
                if has_prompt {
                    return Ok(());
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(GeminiError::Transport(
                    "Timed out waiting for Gemini Web prompt box to become ready. Ensure you are logged in to https://gemini.google.com/app in Chrome.".to_string(),
                ));
            }

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                res = cancel_rx.changed() => {
                    if res.is_ok() && *cancel_rx.borrow() {
                        return Err(GeminiError::Cancelled);
                    }
                }
            }
        }
    }

    async fn best_effort_select_model(&self, conn: &mut CdpConnection, model: ModelChoice) {
        let selectors_json = match serde_json::to_string(&self.selectors) {
            Ok(s) => s,
            Err(_) => return,
        };
        let target_key = model.as_str();

        // Step 1: check current picker button and open menu if it doesn't match target model
        let open_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const aliases = (cfg.model_aliases && cfg.model_aliases[{target:?}]) || [{target:?}];
                const matchesAlias = (text) => {{
                    const lower = (text || '').toLowerCase();
                    return aliases.some(a => lower.includes(a.toLowerCase()));
                }};
                let btn = null;
                for (const s of cfg.model_picker_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el && el.offsetParent !== null) {{ btn = el; break; }}
                    }} catch (_) {{}}
                }}
                if (!btn) return {{ status: 'no_picker' }};
                const current = (btn.innerText || btn.textContent || btn.getAttribute('aria-label') || '').trim();
                if (matchesAlias(current)) {{
                    return {{ status: 'already_selected', current }};
                }}
                btn.click();
                return {{ status: 'opened', current }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        let opened = match conn.evaluate_json(&open_expr).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[gemini-web-acp] model picker check failed: {}", e);
                return;
            }
        };

        let status = opened
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        if status == "already_selected" {
            return;
        }
        if status != "opened" {
            eprintln!(
                "[gemini-web-acp] warning: model picker not found (status={}), continuing with current Gemini Web model",
                status
            );
            return;
        }

        tokio::time::sleep(Duration::from_millis(350)).await;

        let pick_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const aliases = (cfg.model_aliases && cfg.model_aliases[{target:?}]) || [{target:?}];
                const matchesAlias = (text) => {{
                    const lower = (text || '').toLowerCase();
                    return aliases.some(a => lower.includes(a.toLowerCase()));
                }};
                for (const s of cfg.model_menu_items || []) {{
                    try {{
                        const items = Array.from(document.querySelectorAll(s));
                        for (const item of items) {{
                            const text = (item.innerText || item.textContent || '').trim();
                            if (matchesAlias(text)) {{
                                item.click();
                                return {{ status: 'selected', text }};
                            }}
                        }}
                    }} catch (_) {{}}
                }}
                // Dismiss menu gracefully if option was not found
                document.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Escape', bubbles: true }}));
                return {{ status: 'option_not_found' }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        match conn.evaluate_json(&pick_expr).await {
            Ok(res) => {
                let st = res.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st != "selected" {
                    eprintln!(
                        "[gemini-web-acp] warning: could not select model '{}' (status={}), continuing with current model",
                        target_key, st
                    );
                } else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            Err(e) => {
                eprintln!(
                    "[gemini-web-acp] warning: error selecting model '{}': {}",
                    target_key, e
                );
            }
        }
    }

    async fn read_baseline_counts(&self, conn: &mut CdpConnection) -> Result<usize, String> {
        let selectors_json = serde_json::to_string(&self.selectors).map_err(|e| e.to_string())?;
        let expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                let maxResponses = 0;
                for (const s of cfg.response_containers || []) {{
                    try {{
                        const n = document.querySelectorAll(s).length;
                        if (n > maxResponses) maxResponses = n;
                    }} catch (_) {{}}
                }}
                return maxResponses;
            }})()"#,
            cfg = selectors_json
        );
        let val = conn.evaluate_json(&expr).await?;
        Ok(val.as_u64().unwrap_or(0) as usize)
    }

    async fn submit_prompt(
        &self,
        conn: &mut CdpConnection,
        prompt_text: &str,
    ) -> Result<(), GeminiError> {
        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;

        // Focus and clear prompt input
        let focus_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                for (const s of cfg.prompt_input || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el) {{
                            el.focus();
                            if ('value' in el && el.tagName === 'TEXTAREA') {{
                                el.value = '';
                            }} else {{
                                const sel = window.getSelection();
                                const range = document.createRange();
                                range.selectNodeContents(el);
                                sel.removeAllRanges();
                                sel.addRange(range);
                                document.execCommand('delete', false);
                            }}
                            return {{ ok: true, selector: s }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ ok: false }};
            }})()"#,
            cfg = selectors_json
        );

        let focused = conn
            .evaluate_json(&focus_expr)
            .await
            .map_err(GeminiError::Transport)?;
        if !focused.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(GeminiError::Transport(
                "Could not locate Gemini Web prompt input box".to_string(),
            ));
        }

        // Insert text via CDP Input.insertText (cleanest for Angular/Quill/ProseMirror editors)
        conn.insert_text(prompt_text)
            .await
            .map_err(GeminiError::Transport)?;

        // Verify input is populated; fallback to JS text injection if empty
        let verify_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const text = {prompt_json};
                for (const s of cfg.prompt_input || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el) {{
                            const cur = (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
                            if (cur.length > 0) return {{ ok: true }};
                            el.focus();
                            if (el.tagName === 'TEXTAREA') {{
                                el.value = text;
                            }} else {{
                                el.textContent = text;
                            }}
                            el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                            return {{ ok: true, fallback: true }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ ok: false }};
            }})()"#,
            cfg = selectors_json,
            prompt_json = serde_json::to_string(prompt_text)
                .map_err(|e| GeminiError::Internal(e.to_string()))?
        );
        let _ = conn.evaluate_json(&verify_expr).await;

        tokio::time::sleep(Duration::from_millis(120)).await;

        // Click send button, fallback to pressing Enter
        let send_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                for (const s of cfg.send_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {{
                            el.click();
                            return {{ clicked: true }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ clicked: false }};
            }})()"#,
            cfg = selectors_json
        );

        let sent = conn
            .evaluate_json(&send_expr)
            .await
            .map_err(GeminiError::Transport)?;
        if !sent
            .get("clicked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            conn.press_enter().await.map_err(GeminiError::Transport)?;
        }

        Ok(())
    }

    async fn click_stop_button(&self, conn: &mut CdpConnection) -> Result<(), String> {
        let selectors_json = serde_json::to_string(&self.selectors).map_err(|e| e.to_string())?;
        let expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                for (const s of cfg.stop_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el && el.offsetParent !== null) {{
                            el.click();
                            return true;
                        }}
                    }} catch (_) {{}}
                }}
                return false;
            }})()"#,
            cfg = selectors_json
        );
        let _ = conn.evaluate_json(&expr).await?;
        Ok(())
    }

    async fn capture_dom_snapshot(
        &self,
        conn: &mut CdpConnection,
        baseline_responses: usize,
    ) -> Result<DomSnapshot, String> {
        let selectors_json = serde_json::to_string(&self.selectors).map_err(|e| e.to_string())?;
        let expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const baseline = {baseline};
                const url = window.location.href || '';
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 || rect.height > 0;
                }};
                const findFirstVisible = (list, root = document) => {{
                    for (const s of list || []) {{
                        try {{
                            const els = root.querySelectorAll(s);
                            for (const el of els) {{
                                if (isVisible(el)) return el;
                            }}
                        }} catch (_) {{}}
                    }}
                    return null;
                }};

                // 1. Auth / verification detection
                const hasPrompt = !!(cfg.prompt_input || []).some(s => {{
                    try {{ return !!document.querySelector(s); }} catch (_) {{ return false; }}
                }});
                let authBlocked = null;
                for (const pat of cfg.auth_url_patterns || []) {{
                    if (url.toLowerCase().includes(pat.toLowerCase())) {{
                        authBlocked = 'Redirected to authentication URL: ' + pat;
                        break;
                    }}
                }}
                if (!authBlocked && !hasPrompt) {{
                    const authEl = findFirstVisible(cfg.auth_dom_selectors);
                    if (authEl) {{
                        authBlocked = 'Sign-in or verification element detected';
                    }} else {{
                        const bodyText = (document.body && document.body.innerText) ? document.body.innerText : '';
                        for (const m of cfg.auth_text_markers || []) {{
                            if (bodyText.toLowerCase().includes(m.toLowerCase())) {{
                                authBlocked = 'Verification or sign-in prompt detected: ' + m;
                                break;
                            }}
                        }}
                    }}
                }}

                // 2. Generating status
                const stopBtn = findFirstVisible(cfg.stop_button);
                const streamInd = findFirstVisible(cfg.streaming_indicators);
                const isGenerating = !!(stopBtn || streamInd);

                // 3. Locate newest turn container
                let activeTurn = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const turns = document.querySelectorAll(s);
                        if (turns.length > 0) {{
                            activeTurn = turns[turns.length - 1];
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                const scope = activeTurn || document;

                // 4. Phase 1: Thinking / hidden tool timeline
                let thoughtHeading = null;
                const thoughtItems = [];
                let thoughtComplete = false;
                let thoughtRoot = null;
                for (const s of cfg.thinking_container || []) {{
                    try {{
                        const els = scope.querySelectorAll(s);
                        if (els.length > 0) {{
                            thoughtRoot = els[els.length - 1];
                            break;
                        }}
                    }} catch (_) {{}}
                }}

                if (thoughtRoot) {{
                    for (const s of cfg.thinking_heading || []) {{
                        try {{
                            const h = thoughtRoot.querySelector(s);
                            if (h) {{
                                const t = (h.innerText || h.textContent || '').trim();
                                if (t) {{ thoughtHeading = t; break; }}
                            }}
                        }} catch (_) {{}}
                    }}

                    // Collect tool connector badges (e.g. Http Only Sandbox Bridge)
                    for (const s of cfg.thinking_tool_badges || []) {{
                        try {{
                            const badges = thoughtRoot.querySelectorAll(s);
                            for (const b of badges) {{
                                const t = (b.innerText || b.textContent || '').trim();
                                if (t) thoughtItems.push('[Tool] ' + t);
                            }}
                        }} catch (_) {{}}
                    }}

                    // Collect timeline steps
                    for (const s of cfg.thinking_steps || []) {{
                        try {{
                            const steps = thoughtRoot.querySelectorAll(s);
                            for (const st of steps) {{
                                const t = (st.innerText || st.textContent || '').trim();
                                if (t) thoughtItems.push(t);
                            }}
                            if (steps.length > 0) break;
                        }} catch (_) {{}}
                    }}

                    const fullThoughtText = (thoughtRoot.innerText || thoughtRoot.textContent || '');
                    for (const marker of cfg.thinking_complete_markers || []) {{
                        if (fullThoughtText.includes(marker)) {{
                            thoughtComplete = true;
                            break;
                        }}
                    }}
                }}

                // 5. Phase 2: Latest model response HTML (only if count > baseline)
                let responseHtml = '';
                for (const s of cfg.response_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > baseline) {{
                            const newest = els[els.length - 1];
                            responseHtml = newest.innerHTML || '';
                            break;
                        }}
                    }} catch (_) {{}}
                }}

                return {{
                    url,
                    authBlocked,
                    isGenerating,
                    thoughtHeading,
                    thoughtItems,
                    thoughtComplete,
                    responseHtml
                }};
            }})()"#,
            cfg = selectors_json,
            baseline = baseline_responses
        );

        let val = conn.evaluate_json(&expr).await?;
        Ok(parse_snapshot_value(&val))
    }
}

fn parse_snapshot_value(val: &Value) -> DomSnapshot {
    let url = val
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let auth_blocked = val
        .get("authBlocked")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let is_generating = val
        .get("isGenerating")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let thought_heading = val
        .get("thoughtHeading")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let thought_items = val
        .get("thoughtItems")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let thought_complete = val
        .get("thoughtComplete")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let response_html = val
        .get("responseHtml")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    DomSnapshot {
        url,
        auth_blocked,
        is_generating,
        thought_heading,
        thought_items,
        thought_complete,
        response_html,
    }
}

pub fn is_conversation_url(url: &str) -> bool {
    if !url.contains("gemini.google.com") {
        return false;
    }
    if let Some(idx) = url.find("/app/") {
        let rest = &url[idx + 5..];
        let seg = rest.split(['?', '#', '/']).next().unwrap_or("");
        return !seg.is_empty();
    }
    false
}

pub fn auth_required_error(url: &str, reason: &str) -> GeminiError {
    let message = format!(
        "Authentication or verification required in Gemini Web ({}). 请先在远程调试 Chrome 窗口中登录 Google 账号或完成人机验证后重试。URL: {}",
        reason, url
    );
    GeminiError::AuthRequired {
        message,
        url: url.to_string(),
        reason: reason.to_string(),
    }
}

pub fn run_launch_chrome(args: &LaunchChromeArgs) -> Result<(), String> {
    let (_, port) = parse_http_host_port(&args.cdp_url)?;
    let profile_dir = args.data_dir.join("chrome-profile");
    std::fs::create_dir_all(&profile_dir).map_err(|e| {
        format!(
            "Failed to create Chrome profile directory '{}': {}",
            profile_dir.display(),
            e
        )
    })?;

    let chrome_exe = match &args.chrome_path {
        Some(p) => p.clone(),
        None => detect_chrome_executable().ok_or_else(|| {
            "Could not auto-detect Chrome executable. Pass --chrome-path <path-to-chrome.exe>."
                .to_string()
        })?,
    };

    if !chrome_exe.exists() {
        return Err(format!(
            "Chrome executable not found at '{}'",
            chrome_exe.display()
        ));
    }

    println!("Launching Chrome: {}", chrome_exe.display());
    println!("  Profile dir : {}", profile_dir.display());
    println!("  CDP port    : {}", port);
    println!("  Start URL   : {}", args.url);

    StdCommand::new(&chrome_exe)
        .arg(format!("--remote-debugging-port={}", port))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(&args.url)
        .spawn()
        .map_err(|e| format!("Failed to spawn Chrome: {}", e))?;

    if port != 9222 {
        println!(
            "Chrome launched. Sign in to Gemini Web if prompted, then run 'gemini-web-acp doctor --cdp-url http://127.0.0.1:{}'.",
            port
        );
    } else {
        println!(
            "Chrome launched. Sign in to Gemini Web if prompted, then run 'gemini-web-acp doctor'."
        );
    }
    Ok(())
}

pub fn detect_chrome_executable() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        candidates.push(Path::new(&pf).join("Google\\Chrome\\Application\\chrome.exe"));
        candidates.push(Path::new(&pf).join("Microsoft\\Edge\\Application\\msedge.exe"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        candidates.push(Path::new(&pf86).join("Google\\Chrome\\Application\\chrome.exe"));
        candidates.push(Path::new(&pf86).join("Microsoft\\Edge\\Application\\msedge.exe"));
    }
    if let Ok(lad) = std::env::var("LOCALAPPDATA") {
        candidates.push(Path::new(&lad).join("Google\\Chrome\\Application\\chrome.exe"));
        candidates.push(Path::new(&lad).join("Chromium\\Application\\chrome.exe"));
    }
    candidates.into_iter().find(|p| p.exists())
}

pub async fn run_doctor(args: &DoctorArgs) -> Result<(), String> {
    println!("gemini-web-acp doctor");
    println!("=====================");
    println!("CDP URL  : {}", args.cdp_url);
    println!("Data dir : {}", args.data_dir.display());

    let loaded = SelectorsConfig::load(args.selectors_path.as_deref(), &args.data_dir)?;
    println!("Selectors: {}", loaded.source);

    let cdp = CdpClient::new(args.cdp_url.clone());
    let version = match cdp.version().await {
        Ok(v) => v,
        Err(e) => {
            println!("CDP Status: UNREACHABLE");
            println!("  Error: {}", e);
            println!("  Tip  : Run 'gemini-web-acp launch-chrome' or scripts\\launch-chrome.ps1 first.");
            return Err(e);
        }
    };

    println!("CDP Status: OK");
    println!("  Browser : {}", version.browser);

    let targets = cdp.list_targets().await?;
    let pages: Vec<_> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .collect();
    let gemini_tabs: Vec<_> = pages
        .iter()
        .filter(|t| t.url.contains("gemini.google.com") || t.url.contains("accounts.google.com"))
        .collect();

    println!(
        "Open tabs : {} total page(s), {} Gemini/Google auth tab(s)",
        pages.len(),
        gemini_tabs.len()
    );

    if gemini_tabs.is_empty() {
        println!("  No open Gemini Web tab found. Open https://gemini.google.com/app in this Chrome window.");
        return Ok(());
    }

    let selectors_json = serde_json::to_string(&loaded.config).map_err(|e| e.to_string())?;
    for (idx, tab) in gemini_tabs.iter().enumerate() {
        println!("  [{}] {} | {}", idx + 1, tab.title, tab.url);
        if let Ok(mut conn) = cdp.connect_to_target(&tab.id).await {
            let check_expr = format!(
                r#"(() => {{
                    const cfg = {cfg};
                    const url = window.location.href || '';
                    const hasPrompt = (cfg.prompt_input || []).some(s => {{
                        try {{ return !!document.querySelector(s); }} catch (_) {{ return false; }}
                    }});
                    const authUrl = (cfg.auth_url_patterns || []).find(p => url.toLowerCase().includes(p.toLowerCase())) || null;
                    const authDom = !hasPrompt && (cfg.auth_dom_selectors || []).some(s => {{
                        try {{ return !!document.querySelector(s); }} catch (_) {{ return false; }}
                    }});
                    let modelText = null;
                    for (const s of cfg.model_picker_button || []) {{
                        try {{
                            const el = document.querySelector(s);
                            if (el) {{
                                const raw = (el.innerText || el.textContent || '');
                                modelText = raw.replace(/keyboard_arrow_down/gi, '').replace(/\s+/g, ' ').trim();
                                break;
                            }}
                        }} catch (_) {{}}
                    }}
                    return {{ hasPrompt, authUrl, authDom, modelText }};
                }})()"#,
                cfg = selectors_json
            );
            if let Ok(res) = conn.evaluate_json(&check_expr).await {
                let has_prompt = res
                    .get("hasPrompt")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let auth_url = res.get("authUrl").and_then(|v| v.as_str());
                let auth_dom = res
                    .get("authDom")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let model_text = res.get("modelText").and_then(|v| v.as_str());

                if auth_url.is_some() || auth_dom {
                    println!("      Auth  : SIGN-IN / VERIFICATION REQUIRED (please complete manually in Chrome)");
                } else if has_prompt {
                    println!(
                        "      Auth  : READY (prompt input detected; model picker: {})",
                        model_text.unwrap_or("unknown")
                    );
                } else {
                    println!("      Auth  : UNKNOWN (page still loading or DOM selectors need update)");
                }
            }
        }
    }

    Ok(())
}
