use crate::cdp::{parse_http_host_port, CdpClient, CdpConnection};
use crate::cli::{DoctorArgs, LaunchChromeArgs};
use crate::config::{
    load_persisted_config, save_persisted_cdp_url, DeliveryMode, ModelChoice, GEMINI_APP_URL,
};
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

#[derive(Debug, Clone, Default)]
struct TurnBaseline {
    turn_count: usize,
    response_count: usize,
    last_turn_id: Option<String>,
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
        let (_target_id, mut conn, is_fresh_tab) = self
            .ensure_session_tab(session_id, target_url, &mut cancel_rx)
            .await?;

        self.wait_for_ready_or_auth(&mut conn, &mut cancel_rx, is_fresh_tab)
            .await?;

        // Best-effort model selection
        self.best_effort_select_model(&mut conn, model).await;

        // Snapshot baseline turns/responses so we strictly track ONLY the newly submitted turn
        let baseline = self
            .read_turn_baseline(&mut conn)
            .await
            .map_err(GeminiError::Transport)?;

        // Submit prompt cleanly via Lexical-compatible standard input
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
                .capture_dom_snapshot(&mut conn, &baseline)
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
    ) -> Result<(String, CdpConnection, bool), GeminiError> {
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
                let mut navigated = false;
                if is_conversation_url(target_url) && !target.url.starts_with(target_url) {
                    conn.navigate(target_url)
                        .await
                        .map_err(GeminiError::Transport)?;
                    navigated = true;
                } else if !target.url.contains("gemini.google.com") {
                    conn.navigate(target_url)
                        .await
                        .map_err(GeminiError::Transport)?;
                    navigated = true;
                }
                return Ok((tid, conn, navigated));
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
        Ok((tid, conn, true))
    }

    async fn wait_for_ready_or_auth(
        &self,
        conn: &mut CdpConnection,
        cancel_rx: &mut watch::Receiver<bool>,
        is_fresh_tab: bool,
    ) -> Result<(), GeminiError> {
        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let mut first_prompt_seen_at: Option<tokio::time::Instant> = None;

        loop {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }

            let expr = format!(
                r#"(() => {{
                    const cfg = {cfg};
                    const url = window.location.href || '';
                    const ready = document.readyState || 'loading';
                    const isVisible = (el) => {{
                        if (!el) return false;
                        const style = window.getComputedStyle(el);
                        if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0;
                    }};
                    const findFirstVisible = (list) => {{
                        for (const s of list || []) {{
                            try {{
                                const els = document.querySelectorAll(s);
                                for (const el of els) {{
                                    if (isVisible(el)) return el;
                                }}
                            }} catch (_) {{}}
                        }}
                        return null;
                    }};
                    const promptEl = findFirstVisible(cfg.prompt_input);
                    const hasPrompt = !!promptEl;
                    const hasModelPicker = !!findFirstVisible(cfg.model_picker_button);
                    const isGeminiHost = url.includes('gemini.google.com');
                    let authReason = null;
                    for (const pat of cfg.auth_url_patterns || []) {{
                        if (url.toLowerCase().includes(pat.toLowerCase())) {{
                            authReason = 'Redirected to authentication URL: ' + pat;
                            break;
                        }}
                    }}
                    if (!authReason && !hasPrompt && ready === 'complete') {{
                        const authEl = findFirstVisible(cfg.auth_dom_selectors);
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
                    return {{ url, ready, hasPrompt, hasModelPicker, isGeminiHost, authReason }};
                }})()"#,
                cfg = selectors_json
            );

            if let Ok(val) = conn.evaluate_json(&expr).await {
                let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let ready = val.get("ready").and_then(|v| v.as_str()).unwrap_or("");
                let has_prompt = val
                    .get("hasPrompt")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let has_model_picker = val
                    .get("hasModelPicker")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let is_gemini_host = val
                    .get("isGeminiHost")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if let Some(reason) = val.get("authReason").and_then(|v| v.as_str()) {
                    return Err(auth_required_error(url, reason));
                }

                if has_prompt && is_gemini_host && ready == "complete" {
                    let seen_since =
                        *first_prompt_seen_at.get_or_insert_with(tokio::time::Instant::now);
                    // Wait until composer island is hydrated (model picker rendered) or 3s fallback
                    if has_model_picker || seen_since.elapsed() >= Duration::from_secs(3) {
                        if is_fresh_tab {
                            // Allow Lexical editor & Gemini session bootstrap to finish settling
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(900)) => {}
                                res = cancel_rx.changed() => {
                                    if res.is_ok() && *cancel_rx.borrow() {
                                        return Err(GeminiError::Cancelled);
                                    }
                                }
                            }
                        }
                        return Ok(());
                    }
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

        // Step 1: check current picker button (aria-label + text) and open menu only if different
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
                const aria = (btn.getAttribute('aria-label') || '').trim();
                const text = (btn.innerText || btn.textContent || '').replace(/keyboard_arrow_down/gi, '').trim();
                const combined = (aria + ' ' + text).trim();
                if (matchesAlias(combined)) {{
                    return {{ status: 'already_selected', current: combined }};
                }}
                btn.click();
                return {{ status: 'opened', current: combined }};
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
                    tokio::time::sleep(Duration::from_millis(300)).await;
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

    async fn read_turn_baseline(&self, conn: &mut CdpConnection) -> Result<TurnBaseline, String> {
        let selectors_json = serde_json::to_string(&self.selectors).map_err(|e| e.to_string())?;
        let expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                let turnCount = 0;
                let lastTurnId = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            turnCount = els.length;
                            const last = els[els.length - 1];
                            const idHolder = last.querySelector('[data-model-response-turn-id]') || last;
                            lastTurnId = idHolder.getAttribute('data-model-response-turn-id')
                                || last.getAttribute('data-ve-uid')
                                || null;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                let responseCount = 0;
                for (const s of cfg.response_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            responseCount = els.length;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                return {{ turnCount, responseCount, lastTurnId }};
            }})()"#,
            cfg = selectors_json
        );
        let val = conn.evaluate_json(&expr).await?;
        Ok(TurnBaseline {
            turn_count: val.get("turnCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            response_count: val
                .get("responseCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            last_turn_id: val
                .get("lastTurnId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
        })
    }

    async fn submit_prompt(
        &self,
        conn: &mut CdpConnection,
        prompt_text: &str,
    ) -> Result<(), GeminiError> {
        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;

        // Step 1: Click & focus prompt input, check if draft text exists (never mutate Lexical DOM directly!)
        let focus_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                for (const s of cfg.prompt_input || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el) {{
                            el.scrollIntoView({{ block: 'nearest' }});
                            el.click();
                            el.focus();
                            const existing = (el.tagName === 'TEXTAREA' ? el.value : (el.innerText || el.textContent || '')).trim();
                            return {{ ok: true, selector: s, hasExisting: existing.length > 0, isTextarea: el.tagName === 'TEXTAREA' }};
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

        // Only clear existing draft text via standard keyboard shortcuts (Ctrl+A + Backspace)
        if focused
            .get("hasExisting")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let _ = conn.select_all_and_delete().await;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        // Step 2: Insert text via CDP Input.insertText (cleanest standard input for Lexical & Quill)
        conn.insert_text(prompt_text)
            .await
            .map_err(GeminiError::Transport)?;

        // Step 3: Wait up to 2.5s for Send button to appear & enable (confirms Lexical ingested input!)
        let click_send_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                for (const s of cfg.send_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el && isVisible(el) && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {{
                            el.click();
                            return {{ clicked: true, selector: s }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ clicked: false }};
            }})()"#,
            cfg = selectors_json
        );

        let send_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        let mut clicked = false;
        while tokio::time::Instant::now() < send_deadline {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let res = conn
                .evaluate_json(&click_send_expr)
                .await
                .map_err(GeminiError::Transport)?;
            if res
                .get("clicked")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                clicked = true;
                break;
            }
        }

        if !clicked {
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
        baseline: &TurnBaseline,
    ) -> Result<DomSnapshot, String> {
        let selectors_json = serde_json::to_string(&self.selectors).map_err(|e| e.to_string())?;
        let last_turn_id_json =
            serde_json::to_string(&baseline.last_turn_id).map_err(|e| e.to_string())?;

        let expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const baseTurns = {base_turns};
                const baseResponses = {base_responses};
                const baseLastTurnId = {base_last_id};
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
                const cleanText = (el) => {{
                    if (!el) return '';
                    const clone = el.cloneNode(true);
                    clone.querySelectorAll("[aria-hidden='true'], mat-icon, svg").forEach(n => n.remove());
                    return (clone.innerText || clone.textContent || '').replace(/\s+/g, ' ').trim();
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

                // 2. Locate NEWEST turn container (strictly newer than baseline!)
                let newTurn = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const turns = document.querySelectorAll(s);
                        if (turns.length > 0) {{
                            const candidate = turns[turns.length - 1];
                            const idHolder = candidate.querySelector('[data-model-response-turn-id]') || candidate;
                            const candId = idHolder.getAttribute('data-model-response-turn-id')
                                || candidate.getAttribute('data-ve-uid')
                                || null;
                            if (turns.length > baseTurns || (candId && candId !== baseLastTurnId)) {{
                                newTurn = candidate;
                            }}
                            break;
                        }}
                    }} catch (_) {{}}
                }}

                // 3. Generating & positive completion status:
                // stop button, streaming indicators, unsettled new turn, or newTurn without body yet.
                // Positive completion: response action bar / copy button visible (and data-turn-status==='settled' when present).
                const stopBtn = findFirstVisible(cfg.stop_button);
                const streamInd = findFirstVisible(cfg.streaming_indicators);
                const newTurnStatus = newTurn ? (newTurn.getAttribute('data-turn-status') || '') : '';
                const hasTurnStatusAttr = !!(newTurn && newTurn.hasAttribute('data-turn-status'));
                const turnSettled = hasTurnStatusAttr && newTurnStatus.toLowerCase() === 'settled';
                const turnNotSettled = hasTurnStatusAttr && !turnSettled;
                const bodyEl = newTurn
                    ? (newTurn.querySelector('[data-model-response-turn-id]')
                        || newTurn.querySelector('message-content .markdown')
                        || newTurn.querySelector('.markdown-main-panel')
                        || newTurn.querySelector('.markdown'))
                    : null;
                const awaitingBody = !!(newTurn && !bodyEl && !turnSettled);
                const hasCompletionBar = !!(newTurn && findFirstVisible(cfg.completion_indicators, newTurn));
                const completionConfirmed = newTurn
                    ? (hasTurnStatusAttr ? (turnSettled && hasCompletionBar) : hasCompletionBar)
                    : null;
                const isGenerating = !!(stopBtn || streamInd || turnNotSettled || awaitingBody);

                // 4. Phase 1: Thinking / hidden tool timeline (strictly scoped to newTurn!)
                let thoughtHeading = null;
                const thoughtItems = [];
                let thoughtComplete = false;
                if (newTurn) {{
                    let thoughtRoot = null;
                    for (const s of cfg.thinking_container || []) {{
                        try {{
                            const els = newTurn.querySelectorAll(s);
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
                                    const t = cleanText(h);
                                    if (t) {{ thoughtHeading = t; break; }}
                                }}
                            }} catch (_) {{}}
                        }}

                        // Collect tool connector badges (e.g. Http Only Sandbox Bridge)
                        for (const s of cfg.thinking_tool_badges || []) {{
                            try {{
                                const badges = thoughtRoot.querySelectorAll(s);
                                for (const b of badges) {{
                                    const t = cleanText(b);
                                    if (t) thoughtItems.push('[Tool] ' + t);
                                }}
                            }} catch (_) {{}}
                        }}

                        // Collect timeline steps
                        for (const s of cfg.thinking_steps || []) {{
                            try {{
                                const steps = thoughtRoot.querySelectorAll(s);
                                for (const st of steps) {{
                                    const t = cleanText(st);
                                    if (t) thoughtItems.push(t);
                                }}
                                if (steps.length > 0) break;
                            }} catch (_) {{}}
                        }}

                        const fullThoughtText = cleanText(thoughtRoot);
                        for (const marker of cfg.thinking_complete_markers || []) {{
                            if (fullThoughtText.includes(marker)) {{
                                thoughtComplete = true;
                                break;
                            }}
                        }}
                    }} else if (!bodyEl) {{
                        // Pre-body loading state (e.g., "Thinking…"): emit as thought, NEVER as answer body!
                        const pendingText = cleanText(newTurn);
                        if (pendingText && pendingText.length <= 120) {{
                            thoughtHeading = pendingText;
                        }}
                    }}
                }}

                // 5. Phase 2: Latest model response HTML & ordered top-level block HTMLs
                // (strictly scoped to real response body, NEVER raw section wrapper)
                const stripExcluded = (el) => {{
                    const clone = el.cloneNode(true);
                    for (const ex of cfg.response_exclude_selectors || []) {{
                        try {{
                            clone.querySelectorAll(ex).forEach(n => n.remove());
                        }} catch (_) {{}}
                    }}
                    return clone;
                }};
                const extractCleanHtml = (el) => {{
                    if (!el) return '';
                    return stripExcluded(el).innerHTML || '';
                }};
                const extractCleanBlocks = (el) => {{
                    if (!el) return [];
                    const clone = stripExcluded(el);
                    const leafTags = new Set([
                        'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
                        'ul', 'ol', 'table', 'pre', 'blockquote', 'hr', 'code-block'
                    ]);
                    const hasProseOutsideTable = (node) => {{
                        for (const el of node.querySelectorAll('p, ul, ol, h1, h2, h3, h4, h5, h6, pre, blockquote')) {{
                            if (!el.closest('table')) return true;
                        }}
                        return false;
                    }};
                    const isLeafBlock = (node) => {{
                        if (!node || node.nodeType !== 1) return false;
                        const tag = node.tagName.toLowerCase();
                        if (leafTags.has(tag) || node.classList.contains('code-block')) return true;
                        if (tag === 'div' && node.querySelector('table') && !hasProseOutsideTable(node)) {{
                            return true;
                        }}
                        return false;
                    }};
                    let container = clone;
                    while (container.children.length === 1) {{
                        const only = container.children[0];
                        if (only.tagName.toLowerCase() !== 'div' || isLeafBlock(only)) break;
                        const hasDirectText = Array.from(container.childNodes).some(
                            n => n.nodeType === 3 && (n.nodeValue || '').trim().length > 0
                        );
                        if (hasDirectText) break;
                        container = only;
                    }}
                    const blocks = [];
                    for (const child of Array.from(container.children)) {{
                        const html = (child.outerHTML || '').trim();
                        const text = (child.innerText || child.textContent || '').trim();
                        if (html && (text.length > 0 || child.querySelector('hr, img'))) {{
                            blocks.push(html);
                        }}
                    }}
                    if (blocks.length === 0) {{
                        const fallback = (clone.innerHTML || '').trim();
                        if (fallback) blocks.push(fallback);
                    }}
                    return blocks;
                }};

                let responseHtml = '';
                let responseBlocksHtml = [];
                if (bodyEl) {{
                    responseHtml = extractCleanHtml(bodyEl);
                    responseBlocksHtml = extractCleanBlocks(bodyEl);
                }} else if (!newTurn) {{
                    for (const s of cfg.response_containers || []) {{
                        try {{
                            const els = document.querySelectorAll(s);
                            if (els.length > baseResponses) {{
                                const targetEl = els[els.length - 1];
                                responseHtml = extractCleanHtml(targetEl);
                                responseBlocksHtml = extractCleanBlocks(targetEl);
                                break;
                            }}
                        }} catch (_) {{}}
                    }}
                }}

                return {{
                    url,
                    authBlocked,
                    isGenerating,
                    completionConfirmed,
                    thoughtHeading,
                    thoughtItems,
                    thoughtComplete,
                    responseHtml,
                    responseBlocksHtml
                }};
            }})()"#,
            cfg = selectors_json,
            base_turns = baseline.turn_count,
            base_responses = baseline.response_count,
            base_last_id = last_turn_id_json,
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
    let completion_confirmed = val.get("completionConfirmed").and_then(|v| v.as_bool());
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
    let response_blocks_html = val
        .get("responseBlocksHtml")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    DomSnapshot {
        url,
        auth_blocked,
        is_generating,
        completion_confirmed,
        thought_heading,
        thought_items,
        thought_complete,
        response_html,
        response_blocks_html,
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

pub async fn run_launch_chrome(args: &LaunchChromeArgs) -> Result<(), String> {
    let (_, port) = parse_http_host_port(&args.cdp_url)?;
    let profile_dir = args.data_dir.join("chrome-profile");
    std::fs::create_dir_all(&profile_dir).map_err(|e| {
        format!(
            "Failed to create Chrome profile directory '{}': {}",
            profile_dir.display(),
            e
        )
    })?;

    let persisted_path = save_persisted_cdp_url(&args.data_dir, &args.cdp_url)?;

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
    println!("  CDP URL     : {}", args.cdp_url);
    println!("  Config      : {}", persisted_path.display());
    println!("  Start URL   : {}", args.url);
    if args.background {
        println!("  Mode        : background (off-taskbar once CDP is ready)");
    }

    StdCommand::new(&chrome_exe)
        .arg(format!("--remote-debugging-port={}", port))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-backgrounding-occluded-windows")
        .arg("--disable-renderer-backgrounding")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-features=CalculateNativeWinOcclusion")
        .arg(&args.url)
        .spawn()
        .map_err(|e| format!("Failed to spawn Chrome: {}", e))?;

    if args.background {
        let cdp = CdpClient::new(args.cdp_url.clone());
        let mut ready = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if cdp.version().await.is_ok() {
                ready = true;
                break;
            }
        }
        if ready {
            // Brief settle for top-level Chrome_WidgetWin_1 creation
            tokio::time::sleep(Duration::from_millis(500)).await;
            match crate::window_ctrl::hide_chrome_windows(&args.cdp_url, &args.data_dir) {
                Ok(summary) => {
                    println!(
                        "Dedicated Chrome hidden off-taskbar (PID {:?}, rect {}x{} at {},{}). Run 'gemini-web-acp show-chrome' to reveal.",
                        summary.matched_pids,
                        summary.target_rect.width,
                        summary.target_rect.height,
                        summary.target_rect.x,
                        summary.target_rect.y
                    );
                }
                Err(e) => {
                    eprintln!("Warning: Chrome started, but failed to hide window: {}", e);
                }
            }
        } else {
            eprintln!("Warning: Chrome did not expose CDP within 15s; skipping auto-hide.");
        }
    }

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
    if let Some(cfg) = load_persisted_config(&args.data_dir) {
        if let Some(saved) = cfg.cdp_url {
            println!("Config   : {} (cdp_url={})", args.data_dir.join("config.json").display(), saved);
        }
    }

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
                    let responseCount = 0;
                    for (const s of cfg.turn_containers || []) {{
                        try {{
                            const n = document.querySelectorAll(s).length;
                            if (n > 0) {{ responseCount = n; break; }}
                        }} catch (_) {{}}
                    }}
                    return {{ hasPrompt, authUrl, authDom, modelText, responseCount }};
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
                let response_count = res
                    .get("responseCount")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                if auth_url.is_some() || auth_dom {
                    println!("      Auth  : SIGN-IN / VERIFICATION REQUIRED (please complete manually in Chrome)");
                } else if has_prompt {
                    println!(
                        "      Auth  : READY (prompt input detected; model picker: {}; turns: {})",
                        model_text.unwrap_or("unknown"),
                        response_count
                    );
                } else {
                    println!("      Auth  : UNKNOWN (page still loading or DOM selectors need update)");
                }
            }
        }
    }

    Ok(())
}
