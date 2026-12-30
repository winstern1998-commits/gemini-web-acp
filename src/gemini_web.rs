use crate::acp::encode_base64;
use crate::cdp::{parse_http_host_port, CdpClient, CdpConnection};
use crate::cli::{DoctorArgs, LaunchChromeArgs};
use crate::config::{
    load_persisted_config, pick_available_cdp_port, save_persisted_cdp_url, DeliveryMode,
    ModelChoice, SessionMode, GEMINI_APP_URL,
};
use crate::lock::FileLock;
use crate::markdown::{decode_entities, sanitize_image_alt, DEFAULT_GENERATED_IMAGE_ALT};
use crate::media_cache::{
    decode_data_image_url, detect_image_extension, is_animated_image, mime_for_image_extension,
    sha256_hex, MediaCache, MAX_ANIMATED_ATTACHMENT_BYTES, MAX_STATIC_IMAGE_BYTES,
    MOBILE_SAFE_ANIMATED_FILE_BYTES, MOBILE_SAFE_STATIC_IMAGE_BYTES,
};
use crate::selectors::SelectorsConfig;
use crate::state_machine::{
    CaptureEvent, ConfirmationCard, DomSnapshot, PermissionDecision, ReplyImageDescriptor,
    ResponseCaptureMachine, StepOutcome,
};
use crate::tab_pool::ManagedTabStore;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex, RwLock};
use uuid::Uuid;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationButtonAction {
    Confirm,
    AllowAlways,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteConversationOutcome {
    /// Conversation was deleted via Gemini Web sidebar and confirmed absent.
    Deleted,
    /// Sidebar loaded cleanly and conversation was already absent.
    NotFoundInSidebar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnTimeoutKind {
    Idle { idle_timeout_secs: u64 },
    Total { total_timeout_secs: u64 },
}

impl TurnTimeoutKind {
    pub fn to_error_message(&self) -> String {
        match self {
            Self::Idle { idle_timeout_secs } => format!(
                "Timed out after {}s with no new progress from Gemini Web",
                idle_timeout_secs
            ),
            Self::Total { total_timeout_secs } => format!(
                "Timed out after {}s total waiting for Gemini Web response",
                total_timeout_secs
            ),
        }
    }
}

/// Tracks both the activity-based idle timeout and the hard total wall-clock cap
/// for a Gemini Web turn, pausing cleanly while awaiting user permission input.
#[derive(Debug, Clone)]
pub struct TurnTimeoutTracker {
    total_timeout_secs: u64,
    idle_timeout_secs: u64,
    hard_deadline: std::time::Instant,
    last_activity: std::time::Instant,
}

impl TurnTimeoutTracker {
    pub fn new(
        now: std::time::Instant,
        total_timeout_secs: u64,
        idle_timeout_secs: u64,
    ) -> Self {
        Self {
            total_timeout_secs,
            idle_timeout_secs,
            hard_deadline: now + Duration::from_secs(total_timeout_secs),
            last_activity: now,
        }
    }

    /// Record meaningful progress from Gemini Web (resets the idle timeout clock).
    pub fn record_activity(&mut self, now: std::time::Instant) {
        if now > self.last_activity {
            self.last_activity = now;
        }
    }

    /// Account for time spent paused waiting on user input (e.g. `session/request_permission`).
    /// Extends the hard total deadline by `paused` and resets `last_activity` to `now`.
    pub fn record_user_wait(&mut self, paused: Duration, now: std::time::Instant) {
        self.hard_deadline += paused;
        self.record_activity(now);
    }

    /// Check whether either the hard total cap or the activity-based idle timeout has expired.
    pub fn check_expired(&self, now: std::time::Instant) -> Option<TurnTimeoutKind> {
        if now >= self.hard_deadline {
            return Some(TurnTimeoutKind::Total {
                total_timeout_secs: self.total_timeout_secs,
            });
        }
        if self.idle_timeout_secs > 0
            && now.saturating_duration_since(self.last_activity)
                >= Duration::from_secs(self.idle_timeout_secs)
        {
            return Some(TurnTimeoutKind::Idle {
                idle_timeout_secs: self.idle_timeout_secs,
            });
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotActivitySignature {
    url: String,
    turn_id: Option<String>,
    thought_heading: Option<String>,
    thought_items: Vec<String>,
    thought_complete: bool,
    response_html: String,
    response_blocks_html: Vec<String>,
    response_blocks_pending_media: Vec<bool>,
    has_pending_media: bool,
    loaded_reply_image_count: usize,
    confirmation_card_fp: Option<String>,
    confirmation_card_index: Option<usize>,
    turn_error: Option<String>,
}

impl SnapshotActivitySignature {
    fn from_snapshot(s: &DomSnapshot) -> Self {
        let loaded_reply_image_count = s
            .reply_images
            .iter()
            .filter(|img| img.complete && img.natural_width > 0 && img.natural_height > 0)
            .count();
        Self {
            url: s.url.clone(),
            turn_id: s.turn_id.clone(),
            thought_heading: s.thought_heading.clone(),
            thought_items: s.thought_items.clone(),
            thought_complete: s.thought_complete,
            response_html: s.response_html.clone(),
            response_blocks_html: s.response_blocks_html.clone(),
            response_blocks_pending_media: s.response_blocks_pending_media.clone(),
            has_pending_media: s.has_pending_media,
            loaded_reply_image_count,
            confirmation_card_fp: s
                .active_confirmation_card
                .as_ref()
                .map(|c| c.fingerprint.clone()),
            confirmation_card_index: s.active_confirmation_card.as_ref().and_then(|c| c.card_index),
            turn_error: s.turn_error.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageFetchOutcome {
    Cached(String),
    AttachmentEmitted,
    Failed,
}

pub const DEFAULT_ANIMATED_ATTACHMENT_TITLE: &str = "动图附件";

const PER_IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const PER_IMAGE_COMPRESS_TIMEOUT: Duration = Duration::from_secs(20);

/// Build a clean, concise ACP `tool_call` title for an oversized animated image attachment.
pub fn build_animated_attachment_title(raw_alt: &str, is_generated: bool) -> String {
    let trimmed = raw_alt.trim();
    if trimmed.is_empty() {
        return DEFAULT_ANIMATED_ATTACHMENT_TITLE.to_string();
    }
    let clean = sanitize_image_alt(trimmed, is_generated);
    if clean.is_empty() || clean == "Image" || clean == DEFAULT_GENERATED_IMAGE_ALT {
        DEFAULT_ANIMATED_ATTACHMENT_TITLE.to_string()
    } else {
        clean
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnBaseline {
    pub turn_count: usize,
    pub user_turn_count: usize,
    pub response_count: usize,
    pub last_turn_id: Option<String>,
    pub stop_visible: bool,
    pub is_generating: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubmitProbeState {
    pub turn_count: usize,
    pub user_turn_count: usize,
    pub response_count: usize,
    pub last_turn_id: Option<String>,
    pub stop_visible: bool,
    pub is_generating: bool,
    pub composer_text_non_empty: bool,
    pub attachment_preview_count: usize,
    pub send_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubmitExpectation {
    pub has_text: bool,
    pub has_images: bool,
}

/// Scales attachment readiness wait with image count: 15s base + 5s per additional image, capped at 35s.
pub fn upload_wait_timeout(image_count: usize) -> Duration {
    let extra = image_count.saturating_sub(1) as u64;
    Duration::from_secs((15 + extra.saturating_mul(5)).min(35))
}

/// Timeout waiting for the Send button to enable before submitting.
pub fn send_button_wait_timeout(has_images: bool) -> Duration {
    if has_images {
        Duration::from_secs(20)
    } else {
        Duration::from_secs(5)
    }
}

/// Pure decision helper determining whether a prompt submission has succeeded based on
/// baseline vs. post-click DOM probe state.
pub fn is_prompt_submitted(
    baseline: &TurnBaseline,
    probe: &SubmitProbeState,
    expected: SubmitExpectation,
) -> bool {
    let turn_progressed = probe.user_turn_count > baseline.user_turn_count
        || probe.turn_count > baseline.turn_count
        || probe.response_count > baseline.response_count
        || (probe.last_turn_id.is_some() && probe.last_turn_id != baseline.last_turn_id);

    let generation_started = (probe.stop_visible && !baseline.stop_visible)
        || (probe.is_generating && !baseline.is_generating);

    let composer_cleared = match (expected.has_text, expected.has_images) {
        (true, true) => !probe.composer_text_non_empty && probe.attachment_preview_count == 0,
        (true, false) => !probe.composer_text_non_empty,
        (false, true) => probe.attachment_preview_count == 0,
        (false, false) => false,
    };

    turn_progressed || generation_started || composer_cleared
}

/// Strict double-submit guard: only allow retrying a submit click/Enter when the prompt
/// has NOT been submitted, generation is NOT active, AND pending text/attachments are still
/// sitting in the composer.
pub fn should_retry_submit(
    baseline: &TurnBaseline,
    probe: &SubmitProbeState,
    expected: SubmitExpectation,
) -> bool {
    if is_prompt_submitted(baseline, probe, expected) {
        return false;
    }
    if probe.stop_visible || (probe.is_generating && !baseline.is_generating) {
        return false;
    }
    (expected.has_text && probe.composer_text_non_empty)
        || (expected.has_images && probe.attachment_preview_count > 0)
}

pub fn parse_submit_probe_value(val: &Value) -> SubmitProbeState {
    SubmitProbeState {
        turn_count: val.get("turnCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        user_turn_count: val
            .get("userTurnCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        response_count: val
            .get("responseCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        last_turn_id: val
            .get("lastTurnId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        stop_visible: val
            .get("stopVisible")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        is_generating: val
            .get("isGenerating")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        composer_text_non_empty: val
            .get("composerTextNonEmpty")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        attachment_preview_count: val
            .get("attachmentPreviewCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        send_enabled: val
            .get("sendEnabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

async fn sleep_or_cancel(
    duration: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), GeminiError> {
    if *cancel_rx.borrow() {
        return Err(GeminiError::Cancelled);
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        res = cancel_rx.changed() => {
            if res.is_ok() && *cancel_rx.borrow() {
                Err(GeminiError::Cancelled)
            } else {
                Ok(())
            }
        }
    }
}

struct BusyTabGuard {
    tab_store: ManagedTabStore,
    target_id: String,
    final_url: Option<String>,
}

impl BusyTabGuard {
    fn set_url(&mut self, url: String) {
        self.final_url = Some(url);
    }
}

impl Drop for BusyTabGuard {
    fn drop(&mut self) {
        let _ = self
            .tab_store
            .set_busy(&self.target_id, false, self.final_url.as_deref());
    }
}

pub struct GeminiWebManager {
    cdp_url: Arc<RwLock<String>>,
    data_dir: PathBuf,
    selectors: SelectorsConfig,
    delivery_mode: DeliveryMode,
    auto_launch: bool,
    turn_timeout_secs: u64,
    turn_idle_timeout_secs: u64,
    max_open_tabs: usize,
    tab_store: ManagedTabStore,
    session_tabs: Arc<Mutex<HashMap<String, String>>>,
}

impl GeminiWebManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cdp_url: String,
        data_dir: PathBuf,
        selectors: SelectorsConfig,
        delivery_mode: DeliveryMode,
        auto_launch: bool,
        turn_timeout_secs: u64,
        turn_idle_timeout_secs: u64,
        max_open_tabs: usize,
    ) -> Self {
        let tab_store = ManagedTabStore::new(&data_dir);
        Self {
            cdp_url: Arc::new(RwLock::new(cdp_url)),
            data_dir,
            selectors,
            delivery_mode,
            auto_launch,
            turn_timeout_secs: turn_timeout_secs.max(30),
            turn_idle_timeout_secs,
            max_open_tabs: max_open_tabs.max(1),
            tab_store,
            session_tabs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn current_cdp_url(&self) -> String {
        self.cdp_url.read().await.clone()
    }

    /// Ensure dedicated Chrome CDP is reachable. If unreachable and `auto_launch` is enabled,
    /// acquires a cross-process lock, re-checks CDP, picks a free port if needed, spawns Chrome
    /// in background off-taskbar mode with anti-throttling flags, and persists the port to config.json.
    pub async fn ensure_cdp_ready(&self) -> Result<CdpClient, GeminiError> {
        let cur_url = self.current_cdp_url().await;
        let client = CdpClient::new(cur_url.clone());
        if client.version().await.is_ok() {
            return Ok(client);
        }

        if !self.auto_launch {
            return Err(GeminiError::Transport(format!(
                "Cannot connect to Chrome CDP at {} (auto-launch disabled). Start Chrome via 'gemini-web-acp launch-chrome' or scripts/launch-chrome.ps1.",
                cur_url
            )));
        }

        // Cross-process OS lock so concurrent Orca chats never race to spawn duplicate Chrome instances
        let lock_path = self.data_dir.join("chrome-launch.lock");
        let _lock = tokio::task::spawn_blocking(move || {
            FileLock::acquire(lock_path, Duration::from_secs(25))
        })
        .await
        .map_err(|e| GeminiError::Internal(format!("Lock task join error: {}", e)))?
        .map_err(GeminiError::Transport)?;

        // Re-check current URL AND persisted config.json (another process may have just launched Chrome)
        if let Some(cfg) = load_persisted_config(&self.data_dir) {
            if let Some(saved_url) = cfg.cdp_url {
                let saved_client = CdpClient::new(saved_url.clone());
                if saved_client.version().await.is_ok() {
                    *self.cdp_url.write().await = saved_url;
                    return Ok(saved_client);
                }
            }
        }
        if client.version().await.is_ok() {
            return Ok(client);
        }

        // Pick an available port (fallback starting at 9223 if default 9222 is occupied by non-Chrome like svchost)
        let (host, preferred_port) =
            parse_http_host_port(&cur_url).unwrap_or_else(|_| ("127.0.0.1".to_string(), 9222));
        let chosen_port = pick_available_cdp_port(preferred_port);
        let chosen_url = format!("http://{}:{}", host, chosen_port);

        eprintln!(
            "[gemini-web-acp] CDP unreachable at {}; auto-launching dedicated Chrome in background on {}",
            cur_url, chosen_url
        );

        let launch_args = LaunchChromeArgs {
            cdp_url: chosen_url.clone(),
            data_dir: self.data_dir.clone(),
            chrome_path: None,
            url: GEMINI_APP_URL.to_string(),
            background: true,
        };
        spawn_dedicated_chrome(&launch_args).map_err(GeminiError::Transport)?;

        let new_client = CdpClient::new(chosen_url.clone());
        let mut ready = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if new_client.version().await.is_ok() {
                ready = true;
                break;
            }
        }

        if !ready {
            return Err(GeminiError::Transport(format!(
                "Auto-launched Chrome did not expose CDP at {} within 15s.",
                chosen_url
            )));
        }

        // Persist config.json ONLY after CDP /json/version is confirmed live
        if let Err(e) = save_persisted_cdp_url(&self.data_dir, &chosen_url) {
            eprintln!(
                "[gemini-web-acp] warning: failed to persist cdp_url to config.json: {}",
                e
            );
        }

        // Brief settle then hide dedicated Chrome off-taskbar
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Err(e) = crate::window_ctrl::hide_chrome_windows(&chosen_url, &self.data_dir) {
            eprintln!(
                "[gemini-web-acp] warning: auto-launched Chrome could not be hidden off-taskbar: {}",
                e
            );
        }

        *self.cdp_url.write().await = chosen_url;
        Ok(new_client)
    }

    pub async fn run_prompt<F, U, P, PFut>(
        &self,
        session_id: &str,
        prompt_text: &str,
        image_paths: &[String],
        model: ModelChoice,
        session_mode: SessionMode,
        existing_conversation_url: Option<&str>,
        cancel_rx: watch::Receiver<bool>,
        on_event: F,
        on_conversation_url: U,
        on_confirmation: P,
    ) -> Result<PromptRunResult, GeminiError>
    where
        F: FnMut(CaptureEvent),
        U: FnMut(String),
        P: FnMut(ConfirmationCard, watch::Receiver<bool>) -> PFut,
        PFut: Future<Output = PermissionDecision>,
    {
        self.run_prompt_with_delivery_mode(
            session_id,
            prompt_text,
            image_paths,
            model,
            session_mode,
            existing_conversation_url,
            self.delivery_mode,
            cancel_rx,
            on_event,
            on_conversation_url,
            on_confirmation,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_prompt_with_delivery_mode<F, U, P, PFut>(
        &self,
        session_id: &str,
        prompt_text: &str,
        image_paths: &[String],
        model: ModelChoice,
        session_mode: SessionMode,
        existing_conversation_url: Option<&str>,
        delivery_mode: DeliveryMode,
        mut cancel_rx: watch::Receiver<bool>,
        mut on_event: F,
        mut on_conversation_url: U,
        mut on_confirmation: P,
    ) -> Result<PromptRunResult, GeminiError>
    where
        F: FnMut(CaptureEvent),
        U: FnMut(String),
        P: FnMut(ConfirmationCard, watch::Receiver<bool>) -> PFut,
        PFut: Future<Output = PermissionDecision>,
    {
        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }

        let cdp = self.ensure_cdp_ready().await?;
        let target_url = existing_conversation_url.unwrap_or(GEMINI_APP_URL);

        // Short cross-process coordination lock around critical setup steps
        // (tab creation/LRU recycling, hydration check, model switch, image upload, prompt submit)
        // Released BEFORE entering the long polling loop so concurrent chats stream in parallel!
        let setup_lock_path = self.data_dir.join("cdp-setup.lock");
        let setup_lock = tokio::task::spawn_blocking(move || {
            FileLock::acquire(setup_lock_path, Duration::from_secs(30))
        })
        .await
        .map_err(|e| GeminiError::Internal(format!("Setup lock join error: {}", e)))?
        .map_err(GeminiError::Transport)?;

        let (target_id, mut conn, is_fresh_tab, mut busy_guard) = self
            .ensure_session_tab(&cdp, session_id, target_url, &mut cancel_rx)
            .await?;

        self.wait_for_ready_or_auth(&mut conn, &mut cancel_rx, is_fresh_tab)
            .await?;

        // Select Gemini Web conversation mode (Task vs Chat) on fresh /app new-chat tabs BEFORE model selection
        if existing_conversation_url.is_none() {
            self.best_effort_select_session_mode(&mut conn, session_mode, &mut cancel_rx)
                .await?;
        }

        // Best-effort model selection
        self.best_effort_select_model(&mut conn, model).await;

        // Snapshot baseline turns/responses so we strictly track ONLY the newly submitted turn
        let baseline = self
            .read_turn_baseline(&mut conn)
            .await
            .map_err(GeminiError::Transport)?;

        // Upload image attachments if present
        if !image_paths.is_empty() {
            self.upload_images(&mut conn, image_paths, &mut cancel_rx)
                .await?;
        }

        // Submit prompt cleanly via Lexical-compatible standard input, with post-click verification & safe retry
        self.submit_prompt(
            &mut conn,
            prompt_text,
            !image_paths.is_empty(),
            &baseline,
            &mut cancel_rx,
        )
        .await?;

        // Release cross-process setup lock now that the turn is actively streaming!
        drop(setup_lock);

        // Poll two-phase DOM state machine
        let mut machine = ResponseCaptureMachine::new(delivery_mode);
        let mut captured_url = existing_conversation_url.map(|s| s.to_string());
        let mut timeout_tracker = TurnTimeoutTracker::new(
            std::time::Instant::now(),
            self.turn_timeout_secs,
            self.turn_idle_timeout_secs,
        );
        let mut last_snapshot_sig: Option<SnapshotActivitySignature> = None;
        let media_cache = MediaCache::new(&self.data_dir);
        let mut resolved_images: HashMap<String, ImageFetchOutcome> = HashMap::new();
        let mut emitted_attachment_hashes: HashSet<String> = HashSet::new();
        let mut main_frame_id: Option<String> = None;

        loop {
            if *cancel_rx.borrow() {
                let _ = self.click_stop_button(&mut conn).await;
                tokio::time::sleep(Duration::from_millis(250)).await;
                return Err(GeminiError::Cancelled);
            }

            if let Some(kind) = timeout_tracker.check_expired(std::time::Instant::now()) {
                return Err(GeminiError::Internal(kind.to_error_message()));
            }

            let mut snapshot = self
                .capture_dom_snapshot(&mut conn, &baseline)
                .await
                .map_err(GeminiError::Transport)?;

            let (newly_resolved, newly_attached) = resolve_reply_images(
                &mut conn,
                &mut main_frame_id,
                &media_cache,
                &snapshot.reply_images,
                &mut resolved_images,
                &mut emitted_attachment_hashes,
                &mut cancel_rx,
                &mut on_event,
            )
            .await?;
            if newly_attached > 0 {
                machine.record_media_attachment_emitted();
            }
            if newly_resolved > 0 || newly_attached > 0 {
                timeout_tracker.record_activity(std::time::Instant::now());
            }
            if !resolved_images.is_empty() {
                rewrite_snapshot_reply_images(&mut snapshot, &resolved_images);
            }

            let poll_now = std::time::Instant::now();
            let snap_sig = SnapshotActivitySignature::from_snapshot(&snapshot);
            if let Some(prev) = &last_snapshot_sig {
                if *prev != snap_sig {
                    timeout_tracker.record_activity(poll_now);
                    last_snapshot_sig = Some(snap_sig);
                }
            } else {
                last_snapshot_sig = Some(snap_sig);
            }

            // Capture redirected conversation URL (/app/<chat_id>)
            if is_conversation_url(&snapshot.url) && captured_url.as_deref() != Some(&snapshot.url)
            {
                timeout_tracker.record_activity(poll_now);
                captured_url = Some(snapshot.url.clone());
                busy_guard.set_url(snapshot.url.clone());
                on_conversation_url(snapshot.url.clone());
            }

            match machine.step(&snapshot) {
                StepOutcome::AuthRequired(reason) => {
                    return Err(auth_required_error(&snapshot.url, &reason));
                }
                StepOutcome::Failed(msg) => {
                    return Err(GeminiError::Transport(format!("Gemini Web error: {}", msg)));
                }
                StepOutcome::Continue(events) => {
                    if !events.is_empty() {
                        timeout_tracker.record_activity(poll_now);
                    }
                    for ev in events {
                        on_event(ev);
                    }
                }
                StepOutcome::ConfirmationRequired { events, card } => {
                    timeout_tracker.record_activity(poll_now);
                    // 1. Flush any genuine preceding assistant text before opening the native permission card.
                    // Do NOT re-inject the confirmation card title/body as assistant Markdown:
                    // `on_confirmation` renders it via `tool_call` + `session/request_permission`.
                    for ev in events {
                        on_event(ev);
                    }

                    // 2. Pause turn settlement and invoke Orca's native session/request_permission UI
                    let wait_started = std::time::Instant::now();
                    let decision = on_confirmation(card.clone(), cancel_rx.clone()).await;
                    timeout_tracker.record_user_wait(wait_started.elapsed(), std::time::Instant::now());

                    match decision {
                        PermissionDecision::Confirm | PermissionDecision::AllowAlways => {
                            let action = if decision == PermissionDecision::AllowAlways {
                                ConfirmationButtonAction::AllowAlways
                            } else {
                                ConfirmationButtonAction::Confirm
                            };
                            let action_name = if action == ConfirmationButtonAction::AllowAlways {
                                "Always Allow"
                            } else {
                                "Confirm"
                            };
                            let action_label = if action == ConfirmationButtonAction::AllowAlways {
                                card.allow_always_label
                                    .as_deref()
                                    .unwrap_or(&card.confirm_label)
                            } else {
                                card.confirm_label.as_str()
                            };
                            if *cancel_rx.borrow() {
                                let _ = self
                                    .click_confirmation_button(
                                        &mut conn,
                                        &card,
                                        ConfirmationButtonAction::Cancel,
                                    )
                                    .await;
                                return Err(GeminiError::Cancelled);
                            }
                            match self
                                .click_confirmation_button(&mut conn, &card, action)
                                .await
                            {
                                Ok(true) => {
                                    eprintln!(
                                        "[gemini-web-acp] clicked {} ('{}') on hidden Chrome tab for card '{}'",
                                        action_name, action_label, card.title
                                    );
                                }
                                Ok(false) => {
                                    eprintln!(
                                        "[gemini-web-acp] warning: active {} button not found when confirming card '{}'",
                                        action_name, card.title
                                    );
                                }
                                Err(e) => {
                                    eprintln!(
                                        "[gemini-web-acp] warning: failed clicking {} on card '{}': {}",
                                        action_name, card.title, e
                                    );
                                }
                            }
                            machine.begin_post_confirmation_wait();
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                                res = cancel_rx.changed() => {
                                    if res.is_ok() && *cancel_rx.borrow() {
                                        let _ = self.click_stop_button(&mut conn).await;
                                        return Err(GeminiError::Cancelled);
                                    }
                                }
                            }
                            continue;
                        }
                        PermissionDecision::Cancel => {
                            let _ = self
                                .click_confirmation_button(
                                    &mut conn,
                                    &card,
                                    ConfirmationButtonAction::Cancel,
                                )
                                .await;
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            return Ok(PromptRunResult {
                                full_markdown: machine.full_markdown(),
                                thoughts: machine.emitted_thoughts().to_vec(),
                                conversation_url: captured_url,
                            });
                        }
                        PermissionDecision::Cancelled => {
                            let _ = self
                                .click_confirmation_button(
                                    &mut conn,
                                    &card,
                                    ConfirmationButtonAction::Cancel,
                                )
                                .await;
                            return Err(GeminiError::Cancelled);
                        }
                        PermissionDecision::ShowChrome => {
                            // Activate the exact tab in Chrome and reveal the Chrome window, WITHOUT clicking Cancel!
                            if let Err(e) = cdp.activate_tab(&target_id).await {
                                eprintln!(
                                    "[gemini-web-acp] warning: could not activate tab '{}' before show_chrome: {}",
                                    target_id, e
                                );
                            }
                            let active_cdp = self.current_cdp_url().await;
                            if let Err(e) = crate::window_ctrl::show_chrome_windows(
                                &active_cdp,
                                &self.data_dir,
                            ) {
                                eprintln!(
                                    "[gemini-web-acp] warning: show_chrome failed during confirmation handoff: {}",
                                    e
                                );
                            }
                            let handoff_note =
                                "已为你呼出 Chrome 窗口，请在网页端确认或取消该操作。";
                            let mut full_markdown = machine.full_markdown();
                            let chunk = if full_markdown.is_empty() {
                                handoff_note.to_string()
                            } else {
                                format!("\n\n{}", handoff_note)
                            };
                            on_event(CaptureEvent::MessageChunk(chunk));
                            if !full_markdown.is_empty() {
                                full_markdown.push_str("\n\n");
                            }
                            full_markdown.push_str(handoff_note);
                            return Ok(PromptRunResult {
                                full_markdown,
                                thoughts: machine.emitted_thoughts().to_vec(),
                                conversation_url: captured_url,
                            });
                        }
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
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        return Err(GeminiError::Cancelled);
                    }
                }
            }
        }
    }

    async fn ensure_session_tab(
        &self,
        cdp: &CdpClient,
        session_id: &str,
        target_url: &str,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(String, CdpConnection, bool, BusyTabGuard), GeminiError> {
        let targets = cdp.list_targets().await.map_err(GeminiError::Transport)?;
        let mut live_page_ids: HashSet<String> = targets
            .iter()
            .filter(|t| t.target_type == "page")
            .map(|t| t.id.clone())
            .collect();

        let in_memory_id = {
            let map = self.session_tabs.lock().await;
            map.get(session_id).cloned()
        };
        let managed_snapshot = self.tab_store.list();
        let plan = crate::tab_pool::select_reusable_tab_for_session(
            &targets,
            &managed_snapshot,
            session_id,
            in_memory_id.as_deref(),
            target_url,
        );

        // Opportunistically close extra idle duplicates for the same chat_id and redundant bare /app tabs
        // (guaranteed never to close busy tabs, the chosen tab, or the last remaining page tab).
        let mut closed_extra: Vec<String> = Vec::new();
        for dup_id in plan
            .duplicate_chat_tabs_to_close
            .iter()
            .chain(plan.extra_bare_app_tabs_to_close.iter())
        {
            if live_page_ids.len() <= 1 {
                break;
            }
            if cdp.close_tab(dup_id).await.is_ok() {
                live_page_ids.remove(dup_id);
                closed_extra.push(dup_id.clone());
            }
        }
        if !closed_extra.is_empty() {
            let _ = self.tab_store.remove_targets(&closed_extra);
        }

        if let Some(tid) = plan.reuse_target_id {
            if let Some(target) = targets.iter().find(|t| t.id == tid && t.target_type == "page") {
                let mut conn = cdp
                    .connect_to_target(&tid)
                    .await
                    .map_err(GeminiError::Transport)?;
                let mut navigated = false;
                if plan.needs_navigate {
                    conn.navigate(target_url)
                        .await
                        .map_err(GeminiError::Transport)?;
                    navigated = true;
                }
                {
                    let mut map = self.session_tabs.lock().await;
                    map.insert(session_id.to_string(), tid.clone());
                }
                let active_url = if navigated { target_url } else { &target.url };
                let _ = self.tab_store.upsert(
                    &tid,
                    session_id,
                    active_url,
                    true,
                    Some(&live_page_ids),
                );
                // If adopting an unmanaged tab pushed managed count above max_open_tabs,
                // evict oldest idle managed tabs (excluding this active tab).
                let mut protected = HashSet::new();
                protected.insert(tid.clone());
                if let Ok(to_evict) = self.tab_store.plan_evictions_excluding(
                    &live_page_ids,
                    self.max_open_tabs,
                    &protected,
                    false,
                ) {
                    if !to_evict.is_empty() {
                        eprintln!(
                            "[gemini-web-acp] recycling {} oldest idle managed tab(s) (max_open_tabs={})",
                            to_evict.len(),
                            self.max_open_tabs
                        );
                        let mut closed = Vec::new();
                        for old_tid in &to_evict {
                            if live_page_ids.len() <= 1 {
                                break;
                            }
                            if cdp.close_tab(old_tid).await.is_ok() {
                                live_page_ids.remove(old_tid);
                                closed.push(old_tid.clone());
                            }
                        }
                        if !closed.is_empty() {
                            let _ = self.tab_store.remove_targets(&closed);
                        }
                    }
                }
                let guard = BusyTabGuard {
                    tab_store: self.tab_store.clone(),
                    target_id: tid.clone(),
                    final_url: Some(active_url.to_string()),
                };
                return Ok((tid, conn, navigated, guard));
            }
        }

        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }

        // Enforce managed tab LRU cap before creating a new tab (NEVER closes busy or unmanaged user tabs!)
        if let Ok(to_evict) = self
            .tab_store
            .plan_evictions(&live_page_ids, self.max_open_tabs)
        {
            if !to_evict.is_empty() {
                eprintln!(
                    "[gemini-web-acp] recycling {} oldest idle managed tab(s) (max_open_tabs={})",
                    to_evict.len(),
                    self.max_open_tabs
                );
                let mut closed = Vec::new();
                for old_tid in &to_evict {
                    if live_page_ids.len() <= 1 {
                        break;
                    }
                    if cdp.close_tab(old_tid).await.is_ok() {
                        live_page_ids.remove(old_tid);
                        closed.push(old_tid.clone());
                    }
                }
                if !closed.is_empty() {
                    let _ = self.tab_store.remove_targets(&closed);
                }
            }
        }

        let tid = cdp
            .create_tab(target_url)
            .await
            .map_err(GeminiError::Transport)?;
        live_page_ids.insert(tid.clone());
        // Connect BEFORE marking busy=true so a connect_to_target failure never strands a busy tab
        let conn = match cdp.connect_to_target(&tid).await {
            Ok(c) => c,
            Err(e) => {
                let _ = self
                    .tab_store
                    .upsert(&tid, session_id, target_url, false, Some(&live_page_ids));
                return Err(GeminiError::Transport(e));
            }
        };
        {
            let mut map = self.session_tabs.lock().await;
            map.insert(session_id.to_string(), tid.clone());
        }
        let _ = self
            .tab_store
            .upsert(&tid, session_id, target_url, true, Some(&live_page_ids));
        let guard = BusyTabGuard {
            tab_store: self.tab_store.clone(),
            target_id: tid.clone(),
            final_url: Some(target_url.to_string()),
        };
        Ok((tid, conn, true, guard))
    }

    async fn upload_images(
        &self,
        conn: &mut CdpConnection,
        image_paths: &[String],
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), GeminiError> {
        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;

        // Snapshot pre-existing preview count
        let count_previews_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                let maxCount = 0;
                for (const s of cfg.attachment_preview || []) {{
                    try {{
                        const n = document.querySelectorAll(s).length;
                        if (n > maxCount) maxCount = n;
                    }} catch (_) {{}}
                }}
                return maxCount;
            }})()"#,
            cfg = selectors_json
        );
        let initial_previews = conn
            .evaluate_json(&count_previews_expr)
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;

        // Try setting files directly on any already-mounted file input
        let mut uploaded = false;
        for sel in &self.selectors.file_input {
            match conn.set_file_input_files(sel, image_paths).await {
                Ok(true) => {
                    uploaded = true;
                    break;
                }
                Ok(false) => continue,
                Err(e) => {
                    eprintln!(
                        "[gemini-web-acp] setFileInputFiles failed on '{}': {}",
                        sel, e
                    );
                }
            }
        }

        // If file input mounts lazily, open the '+' upload menu and retry
        if !uploaded {
            let open_menu_expr = format!(
                r#"(() => {{
                    const cfg = {cfg};
                    for (const s of cfg.upload_menu_button || []) {{
                        try {{
                            const b = document.querySelector(s);
                            if (b && b.offsetParent !== null) {{
                                b.click();
                                return true;
                            }}
                        }} catch (_) {{}}
                    }}
                    return false;
                }})()"#,
                cfg = selectors_json
            );
            let _ = conn.evaluate_json(&open_menu_expr).await;
            sleep_or_cancel(Duration::from_millis(400), cancel_rx).await?;

            for sel in &self.selectors.file_input {
                if let Ok(true) = conn.set_file_input_files(sel, image_paths).await {
                    uploaded = true;
                    break;
                }
            }
            // Close menu cleanly if still open
            let _ = conn
                .evaluate_json(
                    "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))",
                )
                .await;
        }

        if !uploaded {
            return Err(GeminiError::Transport(
                "Could not locate Gemini Web file upload input (<input type='file'>) for attached image(s)."
                    .to_string(),
            ));
        }

        // Wait scaled by image count (15s base + 5s per extra image, capped at 35s)
        // for attachment preview tile(s), upload spinners to clear, and send button readiness.
        let target_previews = initial_previews + image_paths.len();
        let wait_timeout = upload_wait_timeout(image_paths.len());
        let ready_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                let maxCount = 0;
                for (const s of cfg.attachment_preview || []) {{
                    try {{
                        const n = document.querySelectorAll(s).length;
                        if (n > maxCount) maxCount = n;
                    }} catch (_) {{}}
                }}
                const uploadProgressSelectors = [
                    "[data-testid='attachment-tile'] [role='progressbar']",
                    "[data-testid='attachment-tile'] mat-progress-spinner",
                    "[data-testid='attachment-tile'] mat-spinner",
                    "[data-testid='attachment-tile'] .loading-spinner",
                    "[data-testid='attachment-tile'][aria-busy='true']",
                    "[data-testid='attachment-tile'][data-upload-status='uploading']",
                    "[data-testid='attachment-tile'][data-status='uploading']",
                    "[data-chat-composer-dock] [role='progressbar']",
                    "[data-chat-composer-dock] mat-progress-spinner",
                    "[data-chat-composer-dock] mat-spinner",
                    "[data-chat-composer-dock] .loading-spinner",
                    "[data-chat-composer-dock] [aria-busy='true']"
                ];
                let uploading = false;
                for (const s of uploadProgressSelectors) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        for (const el of els) {{
                            if (isVisible(el)) {{
                                uploading = true;
                                break;
                            }}
                        }}
                        if (uploading) break;
                    }} catch (_) {{}}
                }}
                let sendEnabled = false;
                for (const s of cfg.send_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (
                            el
                            && isVisible(el)
                            && !el.disabled
                            && el.getAttribute('disabled') === null
                            && (el.getAttribute('aria-disabled') || '').toLowerCase() !== 'true'
                        ) {{
                            sendEnabled = true;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                return {{ previews: maxCount, uploading, sendEnabled }};
            }})()"#,
            cfg = selectors_json
        );

        let deadline = tokio::time::Instant::now() + wait_timeout;
        let mut last_previews = initial_previews;
        let mut last_uploading = false;
        let mut last_send_enabled = false;
        while tokio::time::Instant::now() < deadline {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }
            if let Ok(val) = conn.evaluate_json(&ready_expr).await {
                let previews = val.get("previews").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let uploading = val
                    .get("uploading")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let send_enabled = val
                    .get("sendEnabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                last_previews = previews;
                last_uploading = uploading;
                last_send_enabled = send_enabled;
                if previews >= target_previews && !uploading && send_enabled {
                    // Brief settle so Gemini finishes thumbnail upload handoff
                    sleep_or_cancel(Duration::from_millis(300), cancel_rx).await?;
                    return Ok(());
                }
            }
            sleep_or_cancel(Duration::from_millis(200), cancel_rx).await?;
        }

        eprintln!(
            "[gemini-web-acp] warning: timed out after {}s waiting for {} attachment(s) readiness (previews={}/{}, uploading={}, send_enabled={}); continuing to submit",
            wait_timeout.as_secs(),
            image_paths.len(),
            last_previews,
            target_previews,
            last_uploading,
            last_send_enabled
        );
        Ok(())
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
                    if has_model_picker || seen_since.elapsed() >= Duration::from_secs(3) {
                        if is_fresh_tab {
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

    async fn best_effort_select_session_mode(
        &self,
        conn: &mut CdpConnection,
        session_mode: SessionMode,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), GeminiError> {
        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }
        let selectors_json = match serde_json::to_string(&self.selectors) {
            Ok(s) => s,
            Err(_) => return Ok(()),
        };
        let target_key = session_mode.as_str();

        // Click target tab on fresh /app page without stealing OS window focus.
        // Never errors if the page is already a created /app/<id> conversation where the toggle is hidden.
        let click_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const targetKey = {target:?};
                const url = window.location.href || '';
                if (/\/app\/[A-Za-z0-9_-]{{6,}}/.test(url)) {{
                    return {{ status: 'existing_conversation', url }};
                }}
                const isVisible = (el) => {{
                    if (!el || el.offsetParent === null) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                const aliasMap = cfg.session_mode_aliases || {{}};
                const taskAliases = (aliasMap.task || ['task', '任务']).map(s => s.toLowerCase());
                const chatAliases = (aliasMap.chat || ['chat', '对话', '聊天']).map(s => s.toLowerCase());
                const targetAliases = targetKey === 'task' ? taskAliases : chatAliases;
                const cleanLabel = (el) => ((el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().toLowerCase());
                const exactMatch = (el, aliases) => {{
                    const t = cleanLabel(el);
                    const al = (el.getAttribute('aria-label') || '').trim().toLowerCase();
                    return aliases.includes(t) || (al && aliases.includes(al));
                }};
                const isActive = (el) => (
                    el.getAttribute('aria-selected') === 'true'
                    || el.getAttribute('aria-pressed') === 'true'
                    || el.hasAttribute('data-active')
                );

                // Prefer a visible tablist containing BOTH Chat and Task tabs so we never click an unrelated tab
                let targetEl = null;
                const tablists = Array.from(document.querySelectorAll("[role='tablist']"));
                for (const list of tablists) {{
                    if (!isVisible(list)) continue;
                    const tabs = Array.from(list.querySelectorAll("button, [role='tab']")).filter(isVisible);
                    const hasTask = tabs.some(t => exactMatch(t, taskAliases));
                    const hasChat = tabs.some(t => exactMatch(t, chatAliases));
                    if (hasTask && hasChat) {{
                        targetEl = tabs.find(t => exactMatch(t, targetAliases)) || null;
                        if (targetEl) break;
                    }}
                }}

                // Fallback to configured session_mode_tabs selectors
                if (!targetEl) {{
                    for (const s of cfg.session_mode_tabs || []) {{
                        try {{
                            const els = Array.from(document.querySelectorAll(s)).filter(isVisible);
                            const found = els.find(el => exactMatch(el, targetAliases));
                            if (found) {{ targetEl = found; break; }}
                        }} catch (_) {{}}
                    }}
                }}

                if (!targetEl) {{
                    return {{ status: 'toggle_not_found', url }};
                }}
                if (isActive(targetEl)) {{
                    return {{ status: 'already_selected', text: cleanLabel(targetEl) }};
                }}
                targetEl.click();
                return {{ status: 'clicked', text: cleanLabel(targetEl) }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        let clicked = match conn.evaluate_json(&click_expr).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "[gemini-web-acp] warning: session mode '{}' check failed: {}",
                    target_key, e
                );
                return Ok(());
            }
        };

        let status = clicked
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        match status {
            "existing_conversation" => return Ok(()),
            "already_selected" => {
                eprintln!(
                    "[gemini-web-acp] Gemini Web session mode already '{}'",
                    target_key
                );
                return Ok(());
            }
            "clicked" => {}
            other => {
                eprintln!(
                    "[gemini-web-acp] warning: could not locate Chat|Task toggle for session mode '{}' (status={}), continuing",
                    target_key, other
                );
                return Ok(());
            }
        }

        // Verify the toggle reflected the active state without stealing focus (up to ~1.2s),
        // sharing click_expr's visibility, aria-label, and dual-tab tablist scoping.
        let verify_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const targetKey = {target:?};
                const isVisible = (el) => {{
                    if (!el || el.offsetParent === null) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                const aliasMap = cfg.session_mode_aliases || {{}};
                const taskAliases = (aliasMap.task || ['task', '任务']).map(s => s.toLowerCase());
                const chatAliases = (aliasMap.chat || ['chat', '对话', '聊天']).map(s => s.toLowerCase());
                const targetAliases = targetKey === 'task' ? taskAliases : chatAliases;
                const cleanLabel = (el) => ((el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().toLowerCase());
                const exactMatch = (el, aliases) => {{
                    const t = cleanLabel(el);
                    const al = (el.getAttribute('aria-label') || '').trim().toLowerCase();
                    return aliases.includes(t) || (al && aliases.includes(al));
                }};
                const isActive = (el) => (
                    el.getAttribute('aria-selected') === 'true'
                    || el.getAttribute('aria-pressed') === 'true'
                    || el.hasAttribute('data-active')
                );

                let found = null;
                const tablists = Array.from(document.querySelectorAll("[role='tablist']"));
                for (const list of tablists) {{
                    if (!isVisible(list)) continue;
                    const tabs = Array.from(list.querySelectorAll("button, [role='tab']")).filter(isVisible);
                    const hasTask = tabs.some(t => exactMatch(t, taskAliases));
                    const hasChat = tabs.some(t => exactMatch(t, chatAliases));
                    if (hasTask && hasChat) {{
                        found = tabs.find(t => exactMatch(t, targetAliases)) || null;
                        if (found) break;
                    }}
                }}
                if (!found) {{
                    for (const s of cfg.session_mode_tabs || []) {{
                        try {{
                            const els = Array.from(document.querySelectorAll(s)).filter(isVisible);
                            const candidate = els.find(el => exactMatch(el, targetAliases));
                            if (candidate) {{ found = candidate; break; }}
                        }} catch (_) {{}}
                    }}
                }}

                const input = document.querySelector("div[data-test-id='prompt-input'][contenteditable='true'], [role='textbox'][contenteditable='true']");
                return {{
                    active: !!(found && isActive(found)),
                    ariaLabel: input ? (input.getAttribute('aria-label') || '') : ''
                }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        for _ in 0..10 {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                res = cancel_rx.changed() => {
                    if res.is_ok() && *cancel_rx.borrow() {
                        return Err(GeminiError::Cancelled);
                    }
                }
            }
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }
            if let Ok(v) = conn.evaluate_json(&verify_expr).await {
                if v.get("active").and_then(|x| x.as_bool()).unwrap_or(false) {
                    let aria_label = v.get("ariaLabel").and_then(|x| x.as_str()).unwrap_or("");
                    eprintln!(
                        "[gemini-web-acp] selected Gemini Web session mode '{}' (composer='{}')",
                        target_key, aria_label
                    );
                    return Ok(());
                }
            }
        }
        eprintln!(
            "[gemini-web-acp] selected Gemini Web session mode '{}' (clicked; verification pending)",
            target_key
        );
        Ok(())
    }

    async fn best_effort_select_model(&self, conn: &mut CdpConnection, model: ModelChoice) {
        let selectors_json = match serde_json::to_string(&self.selectors) {
            Ok(s) => s,
            Err(_) => return,
        };
        let target_key = model.as_str();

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
                const isMenuVisible = (cfg.model_menu_items || []).some(s => {{
                    try {{
                        return Array.from(document.querySelectorAll(s)).some(el => el && el.offsetParent !== null);
                    }} catch (_) {{ return false; }}
                }});
                if (btn.getAttribute('aria-expanded') === 'true' || isMenuVisible) {{
                    return {{ status: 'opened', current: combined, alreadyOpen: true }};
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

        let pick_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const aliases = (cfg.model_aliases && cfg.model_aliases[{target:?}]) || [{target:?}];
                const matchesAlias = (text) => {{
                    const lower = (text || '').toLowerCase();
                    return aliases.some(a => lower.includes(a.toLowerCase()));
                }};
                const foundTexts = [];
                for (const s of cfg.model_menu_items || []) {{
                    try {{
                        const items = Array.from(document.querySelectorAll(s));
                        for (const item of items) {{
                            if (!item || item.offsetParent === null) continue;
                            const text = (item.innerText || item.textContent || '').replace(/\s+/g, ' ').trim();
                            if (text) foundTexts.push(text);
                            if (matchesAlias(text)) {{
                                item.click();
                                return {{ status: 'selected', text }};
                            }}
                        }}
                    }} catch (_) {{}}
                }}
                if (foundTexts.length === 0) {{
                    return {{ status: 'menu_pending' }};
                }}
                document.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Escape', bubbles: true }}));
                return {{ status: 'option_not_found', available: foundTexts }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        let mut selected = false;
        let mut last_status = "menu_pending".to_string();
        let mut last_available: Vec<String> = Vec::new();
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(120)).await;
            match conn.evaluate_json(&pick_expr).await {
                Ok(res) => {
                    let st = res.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    last_status = st.to_string();
                    if st == "selected" {
                        selected = true;
                        break;
                    }
                    if st == "option_not_found" {
                        last_available = res
                            .get("available")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        break;
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[gemini-web-acp] warning: error selecting model '{}': {}",
                        target_key, e
                    );
                    return;
                }
            }
        }

        if !selected {
            let _ = conn
                .evaluate_json(
                    "document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))",
                )
                .await;
            eprintln!(
                "[gemini-web-acp] warning: could not select model '{}' (status={}, available={:?}), continuing with current model",
                target_key, last_status, last_available
            );
            return;
        }

        // Confirm the picker button label actually reflects the newly selected model (up to ~800ms)
        let verify_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const aliases = (cfg.model_aliases && cfg.model_aliases[{target:?}]) || [{target:?}];
                const matchesAlias = (text) => {{
                    const lower = (text || '').toLowerCase();
                    return aliases.some(a => lower.includes(a.toLowerCase()));
                }};
                for (const s of cfg.model_picker_button || []) {{
                    try {{
                        const btn = document.querySelector(s);
                        if (btn && btn.offsetParent !== null) {{
                            const aria = (btn.getAttribute('aria-label') || '').trim();
                            const text = (btn.innerText || btn.textContent || '').replace(/keyboard_arrow_down/gi, '').replace(/\s+/g, ' ').trim();
                            const combined = (aria + ' ' + text).trim();
                            return {{ matched: matchesAlias(combined), current: combined }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ matched: false, current: '' }};
            }})()"#,
            cfg = selectors_json,
            target = target_key
        );

        let mut confirmed_label = String::new();
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(v) = conn.evaluate_json(&verify_expr).await {
                confirmed_label = v
                    .get("current")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if v.get("matched").and_then(|x| x.as_bool()).unwrap_or(false) {
                    eprintln!(
                        "[gemini-web-acp] switched Gemini Web model to '{}' (picker='{}')",
                        target_key, confirmed_label
                    );
                    return;
                }
            }
        }
        eprintln!(
            "[gemini-web-acp] model '{}' clicked (picker='{}')",
            target_key, confirmed_label
        );
    }

    async fn read_turn_baseline(&self, conn: &mut CdpConnection) -> Result<TurnBaseline, String> {
        let expr = build_read_turn_baseline_expr(&self.selectors)?;
        let val = conn.evaluate_json(&expr).await?;
        Ok(parse_turn_baseline_value(&val))
    }

    async fn probe_submit_state(
        &self,
        conn: &mut CdpConnection,
        selectors_json: &str,
    ) -> Result<SubmitProbeState, String> {
        let expr = build_probe_submit_state_expr_from_json(selectors_json);
        let val = conn.evaluate_json(&expr).await?;
        Ok(parse_submit_probe_value(&val))
    }

    async fn verify_prompt_submitted(
        &self,
        conn: &mut CdpConnection,
        selectors_json: &str,
        baseline: &TurnBaseline,
        expected: SubmitExpectation,
        window: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(bool, Option<SubmitProbeState>), GeminiError> {
        let deadline = tokio::time::Instant::now() + window;
        let mut last_probe: Option<SubmitProbeState> = None;
        loop {
            sleep_or_cancel(Duration::from_millis(150), cancel_rx).await?;
            if let Ok(probe) = self.probe_submit_state(conn, selectors_json).await {
                if is_prompt_submitted(baseline, &probe, expected) {
                    return Ok((true, Some(probe)));
                }
                last_probe = Some(probe);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok((false, last_probe));
            }
        }
    }

    async fn refocus_and_press_enter(
        &self,
        conn: &mut CdpConnection,
        selectors_json: &str,
    ) -> Result<(), GeminiError> {
        let refocus_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                for (const s of cfg.prompt_input || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el) {{ el.focus(); return true; }}
                    }} catch (_) {{}}
                }}
                return false;
            }})()"#,
            cfg = selectors_json
        );
        let _ = conn.evaluate_json(&refocus_expr).await;
        conn.press_enter().await.map_err(GeminiError::Transport)
    }

    async fn submit_prompt(
        &self,
        conn: &mut CdpConnection,
        prompt_text: &str,
        has_images: bool,
        baseline: &TurnBaseline,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), GeminiError> {
        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }

        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;
        let has_text = !prompt_text.trim().is_empty();
        let expected = SubmitExpectation {
            has_text,
            has_images,
        };

        if has_text || !has_images {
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
                                return {{ ok: true, selector: s, hasExisting: existing.length > 0 }};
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

            if focused
                .get("hasExisting")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let _ = conn.select_all_and_delete().await;
                sleep_or_cancel(Duration::from_millis(80), cancel_rx).await?;
            }

            if has_text {
                conn.insert_text(prompt_text)
                    .await
                    .map_err(GeminiError::Transport)?;
            }
        }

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
                        if (
                            el
                            && isVisible(el)
                            && !el.disabled
                            && el.getAttribute('disabled') === null
                            && (el.getAttribute('aria-disabled') || '').toLowerCase() !== 'true'
                        ) {{
                            el.click();
                            return {{ clicked: true, selector: s }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ clicked: false }};
            }})()"#,
            cfg = selectors_json
        );

        const MAX_SUBMIT_ATTEMPTS: usize = 3;
        const VERIFY_WINDOW: Duration = Duration::from_millis(1800);

        for attempt in 1..=MAX_SUBMIT_ATTEMPTS {
            if *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }

            let wait_timeout = if attempt == 1 {
                send_button_wait_timeout(has_images)
            } else if has_images {
                Duration::from_secs(8)
            } else {
                Duration::from_secs(4)
            };

            let send_deadline = tokio::time::Instant::now() + wait_timeout;
            let mut clicked = false;
            while tokio::time::Instant::now() < send_deadline {
                sleep_or_cancel(Duration::from_millis(120), cancel_rx).await?;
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
                // On retry attempts, check if the previous click settled late so we never double-submit
                if attempt > 1 {
                    if let Ok(probe) = self.probe_submit_state(conn, &selectors_json).await {
                        if is_prompt_submitted(baseline, &probe, expected)
                            || !should_retry_submit(baseline, &probe, expected)
                        {
                            return Ok(());
                        }
                    }
                }
            }

            if !clicked {
                // Re-check before Enter fallback so we never double-submit a late-settling click
                if let Ok(probe) = self.probe_submit_state(conn, &selectors_json).await {
                    if is_prompt_submitted(baseline, &probe, expected)
                        || !should_retry_submit(baseline, &probe, expected)
                    {
                        return Ok(());
                    }
                }
                self.refocus_and_press_enter(conn, &selectors_json).await?;
            }

            let (submitted, last_probe) = self
                .verify_prompt_submitted(
                    conn,
                    &selectors_json,
                    baseline,
                    expected,
                    VERIFY_WINDOW,
                    cancel_rx,
                )
                .await?;
            if submitted {
                return Ok(());
            }

            let Some(probe) = last_probe else {
                return Err(GeminiError::Transport(
                    "Failed to verify prompt submission in Gemini Web".to_string(),
                ));
            };

            if !should_retry_submit(baseline, &probe, expected) {
                return Ok(());
            }

            if attempt < MAX_SUBMIT_ATTEMPTS {
                eprintln!(
                    "[gemini-web-acp] warning: prompt still in composer after submit attempt {}/{} (composer_non_empty={}, previews={}, send_enabled={}); retrying...",
                    attempt,
                    MAX_SUBMIT_ATTEMPTS,
                    probe.composer_text_non_empty,
                    probe.attachment_preview_count,
                    probe.send_enabled
                );
                continue;
            }

            // Final attempt: if we clicked send_button and it was swallowed, try Enter fallback once
            if clicked {
                eprintln!(
                    "[gemini-web-acp] warning: send button click did not submit on final attempt {}/{}; trying Enter fallback...",
                    attempt, MAX_SUBMIT_ATTEMPTS
                );
                self.refocus_and_press_enter(conn, &selectors_json).await?;
                let (enter_submitted, enter_probe) = self
                    .verify_prompt_submitted(
                        conn,
                        &selectors_json,
                        baseline,
                        expected,
                        Duration::from_millis(1500),
                        cancel_rx,
                    )
                    .await?;
                if enter_submitted
                    || enter_probe
                        .as_ref()
                        .map(|p| !should_retry_submit(baseline, p, expected))
                        .unwrap_or(false)
                {
                    return Ok(());
                }
            }

            return Err(GeminiError::Transport(
                "Failed to submit prompt to Gemini Web: message remained in composer after retries"
                    .to_string(),
            ));
        }

        Err(GeminiError::Transport(
            "Failed to submit prompt to Gemini Web: message remained in composer after retries"
                .to_string(),
        ))
    }

    async fn click_stop_button(&self, conn: &mut CdpConnection) -> Result<(), String> {
        let click_expr = build_click_stop_button_expr(&self.selectors)?;
        let clicked = conn
            .evaluate_json(&click_expr)
            .await?
            .as_bool()
            .unwrap_or(false);
        if !clicked {
            return Ok(());
        }

        // On the newer Angular frontend in Task/Agent mode, clicking Stop opens a
        // cancel-confirmation dialog ("要取消生成回答吗?" / "Cancel response?").
        // Briefly poll (~900ms, 6 x 150ms) and auto-confirm it when present.
        let confirm_expr = build_confirm_stop_cancel_dialog_expr();
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            match conn.evaluate_json(&confirm_expr).await {
                Ok(val) => {
                    let status = val
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("no_dialog");
                    if status == "confirmed" {
                        let text = val.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        eprintln!(
                            "[gemini-web-acp] confirmed post-stop cancel dialog ('{}')",
                            text
                        );
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        Ok(())
    }

    async fn click_confirmation_button(
        &self,
        conn: &mut CdpConnection,
        card: &ConfirmationCard,
        action: ConfirmationButtonAction,
    ) -> Result<bool, String> {
        let expr = build_click_confirmation_button_expr(&self.selectors, card, action)?;
        let val = conn.evaluate_json(&expr).await?;
        Ok(val.as_bool().unwrap_or(false))
    }

    async fn capture_dom_snapshot(
        &self,
        conn: &mut CdpConnection,
        baseline: &TurnBaseline,
    ) -> Result<DomSnapshot, String> {
        let expr = build_capture_dom_snapshot_expr(&self.selectors, baseline)?;
        let val = conn.evaluate_json(&expr).await?;
        Ok(parse_snapshot_value(&val))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCancelDialogMatch {
    /// Dialog appears to be a delete/destructive modal; must never click anything inside it.
    IgnoredDialog,
    /// Button is a dismiss/keep-going/delete action; must never be clicked.
    RejectedButton,
    /// Button is an explicit confirm-cancel action inside a valid stop-cancel dialog.
    ConfirmCancel,
    /// Button did not match confirm-cancel labels.
    NotMatched,
}

fn normalize_stop_dialog_text(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_stop_dialog_compact_comma(norm: &str) -> String {
    norm.replace('，', ",")
        .replace(", ", ",")
        .replace(" ,", ",")
}

/// Pure helper mirroring the in-browser post-stop cancel-confirmation dialog classifier.
/// Strictly guards against clicking dismiss/keep-going buttons (`不要`, `No`, `Keep going`)
/// or unrelated/delete dialogs (`删除`, `Delete`).
pub fn classify_stop_cancel_dialog_button(
    dialog_text: &str,
    button_label: &str,
) -> StopCancelDialogMatch {
    const DELETE_KEYWORDS: &[&str] = &[
        "delete",
        "删除",
        "刪除",
        "削除",
        "supprimer",
        "löschen",
        "eliminar",
        "permanently remove",
        "remove chat",
    ];
    const DISMISS_SUBSTRINGS: &[&str] = &[
        "不要",
        "不取消",
        "继续",
        "keep going",
        "keep generating",
        "continue",
        "don't cancel",
        "do not cancel",
        "dismiss",
        "close",
        "关闭",
        "保留",
    ];
    const DISMISS_EXACT: &[&str] = &["no", "否", "不"];
    const STOP_DIALOG_CONTEXT_CUES: &[&str] = &[
        "取消生成",
        "取消回答",
        "停止生成",
        "停止回答",
        "要取消",
        "要停止",
        "cancel response",
        "cancel generation",
        "stop generating",
        "stop response",
        "cancel this response",
        "stop this response",
    ];
    const EXPLICIT_CONFIRM_LABELS: &[&str] = &[
        "是,取消",
        "是,停止",
        "确认取消",
        "确定取消",
        "停止生成",
        "取消生成",
        "停止回答",
        "取消回答",
        "yes,cancel",
        "yes,stop",
        "cancel response",
        "stop generating",
        "stop response",
        "cancel generation",
        "confirm cancel",
    ];
    const CONTEXTUAL_SHORT_CONFIRM_LABELS: &[&str] = &["stop", "停止"];

    let dialog_norm = normalize_stop_dialog_text(dialog_text);
    if DELETE_KEYWORDS.iter().any(|kw| dialog_norm.contains(kw)) {
        return StopCancelDialogMatch::IgnoredDialog;
    }

    let btn_norm = normalize_stop_dialog_text(button_label);
    if btn_norm.is_empty() {
        return StopCancelDialogMatch::NotMatched;
    }
    let btn_compact = normalize_stop_dialog_compact_comma(&btn_norm);

    if DELETE_KEYWORDS.iter().any(|kw| btn_norm.contains(kw)) {
        return StopCancelDialogMatch::RejectedButton;
    }
    if DISMISS_SUBSTRINGS.iter().any(|kw| btn_norm.contains(kw)) {
        return StopCancelDialogMatch::RejectedButton;
    }
    if DISMISS_EXACT.iter().any(|ex| {
        btn_compact == *ex
            || btn_compact.starts_with(&format!("{},", ex))
            || btn_norm.starts_with(&format!("{} ", ex))
    }) {
        return StopCancelDialogMatch::RejectedButton;
    }

    if EXPLICIT_CONFIRM_LABELS.iter().any(|lbl| btn_compact == *lbl) {
        return StopCancelDialogMatch::ConfirmCancel;
    }

    let has_stop_context = STOP_DIALOG_CONTEXT_CUES
        .iter()
        .any(|cue| dialog_norm.contains(cue));
    if has_stop_context
        && CONTEXTUAL_SHORT_CONFIRM_LABELS
            .iter()
            .any(|lbl| btn_compact == *lbl)
    {
        return StopCancelDialogMatch::ConfirmCancel;
    }

    StopCancelDialogMatch::NotMatched
}

pub fn build_click_stop_button_expr(selectors: &SelectorsConfig) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                for (const s of cfg.stop_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el && isVisible(el)) {{
                            el.click();
                            return true;
                        }}
                    }} catch (_) {{}}
                }}
                return false;
            }})()"#,
        cfg = selectors_json
    ))
}

pub fn build_confirm_stop_cancel_dialog_expr() -> String {
    r#"(() => {
                const isVisible = (el) => {
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                };
                const isEnabledVisibleButton = (btn) => {
                    if (!btn || !isVisible(btn)) return false;
                    if (btn.disabled) return false;
                    if (btn.getAttribute('disabled') !== null) return false;
                    if ((btn.getAttribute('aria-disabled') || '').toLowerCase() === 'true') return false;
                    return true;
                };
                const cleanText = (el) => {
                    if (!el) return '';
                    const clone = el.cloneNode(true);
                    clone.querySelectorAll("[aria-hidden='true'], mat-icon, svg").forEach(n => n.remove());
                    return (clone.innerText || clone.textContent || '').replace(/\s+/g, ' ').trim();
                };
                const norm = (s) => (s || '').replace(/\s+/g, ' ').trim().toLowerCase();
                const compactComma = (s) => s.replace(/，/g, ',').replace(/,\s+/g, ',').replace(/\s+,/g, ',');

                const DIALOG_SELECTORS = [
                    "[role='dialog']",
                    "[role='alertdialog']",
                    "mat-dialog-container",
                    ".mdc-dialog--open"
                ];
                const DELETE_KEYWORDS = [
                    "delete", "删除", "刪除", "削除", "supprimer", "löschen", "eliminar",
                    "permanently remove", "remove chat"
                ];
                const DISMISS_SUBSTRINGS = [
                    "不要", "不取消", "继续", "keep going", "keep generating", "continue",
                    "don't cancel", "do not cancel", "dismiss", "close", "关闭", "保留"
                ];
                const DISMISS_EXACT = ["no", "否", "不"];
                const STOP_DIALOG_CONTEXT_CUES = [
                    "取消生成", "取消回答", "停止生成", "停止回答", "要取消", "要停止",
                    "cancel response", "cancel generation", "stop generating", "stop response",
                    "cancel this response", "stop this response"
                ];
                const EXPLICIT_CONFIRM_LABELS = [
                    "是,取消", "是,停止", "确认取消", "确定取消", "停止生成", "取消生成",
                    "停止回答", "取消回答", "yes,cancel", "yes,stop", "cancel response",
                    "stop generating", "stop response", "cancel generation", "confirm cancel"
                ];
                const CONTEXTUAL_SHORT_CONFIRM_LABELS = ["stop", "停止"];

                const dialogs = [];
                for (const sel of DIALOG_SELECTORS) {
                    try {
                        for (const d of document.querySelectorAll(sel)) {
                            if (isVisible(d) && !dialogs.includes(d)) dialogs.push(d);
                        }
                    } catch (_) {}
                }
                if (dialogs.length === 0) {
                    return { status: 'no_dialog' };
                }

                let sawIgnored = false;
                for (let idx = dialogs.length - 1; idx >= 0; idx--) {
                    const dialog = dialogs[idx];
                    const dialogText = norm(cleanText(dialog));
                    if (DELETE_KEYWORDS.some(kw => dialogText.includes(kw))) {
                        sawIgnored = true;
                        continue;
                    }
                    const buttons = Array.from(dialog.querySelectorAll('button')).filter(isEnabledVisibleButton);
                    if (buttons.some(b => {
                        const t = norm(cleanText(b) + ' ' + (b.getAttribute('aria-label') || ''));
                        return DELETE_KEYWORDS.some(kw => t.includes(kw));
                    })) {
                        sawIgnored = true;
                        continue;
                    }
                    const hasStopContext = STOP_DIALOG_CONTEXT_CUES.some(cue => dialogText.includes(cue));

                    for (const btn of buttons) {
                        const rawLabel = cleanText(btn) || (btn.getAttribute('aria-label') || '').trim();
                        const btnNorm = norm(rawLabel);
                        if (!btnNorm) continue;
                        const btnCompact = compactComma(btnNorm);
                        if (DELETE_KEYWORDS.some(kw => btnNorm.includes(kw))) continue;
                        if (DISMISS_SUBSTRINGS.some(kw => btnNorm.includes(kw))) continue;
                        if (DISMISS_EXACT.some(ex => btnCompact === ex || btnCompact.startsWith(ex + ',') || btnNorm.startsWith(ex + ' '))) {
                            continue;
                        }
                        const isExplicit = EXPLICIT_CONFIRM_LABELS.includes(btnCompact);
                        const isShortConfirm = hasStopContext && CONTEXTUAL_SHORT_CONFIRM_LABELS.includes(btnCompact);
                        if (isExplicit || isShortConfirm) {
                            btn.click();
                            return { status: 'confirmed', text: rawLabel };
                        }
                    }
                }
                return { status: sawIgnored ? 'ignored_dialog' : 'no_confirm_button' };
            })()"#.to_string()
}

// Assumption: GEMINI-A02 (see docs/ORCA_ASSUMPTIONS.md)
const TURN_STATUS_AND_STREAMING_HELPER_JS: &str = r#"
                const TERMINAL_TURN_STATUSES = new Set(['settled', 'failed', 'error', 'cancelled', 'aborted']);
                const FAILURE_CARD_SELECTOR = "[data-testid='response-failure-inline-card'], [data-test-id='response-failure-inline-card']";
                const FAILURE_MSG_SELECTOR = "[data-testid='response-failure-inline-message'], [data-test-id='response-failure-inline-message']";
                const MODEL_RESPONSE_SELECTOR = "section[data-test-id='model-response'], section[data-testid='model-response'], .conversation-container, conversation-container, model-response";
                const COMPOSER_EXCLUDE_SELECTOR = "[data-chat-composer-dock], [data-testid='attachment-tile'], [data-test-id='attachment-tile'], input-area-v2, rich-textarea, .input-area-container, .text-input-field";

                const isTerminalTurnEl = (turnEl) => {
                    if (!turnEl) return false;
                    const st = (turnEl.getAttribute && turnEl.getAttribute('data-turn-status') || '').trim().toLowerCase();
                    if (TERMINAL_TURN_STATUSES.has(st)) return true;
                    try {
                        if (turnEl.querySelector && turnEl.querySelector(FAILURE_CARD_SELECTOR)) return true;
                    } catch (_) {}
                    return false;
                };

                const extractTurnId = (turnEl) => {
                    if (!turnEl) return null;
                    const idHolder = (turnEl.querySelector && turnEl.querySelector('[data-model-response-turn-id]')) || turnEl;
                    const rawRespId = (idHolder.getAttribute && idHolder.getAttribute('data-model-response-turn-id') || '').trim();
                    if (rawRespId) return rawRespId;
                    const rawVeUid = (turnEl.getAttribute && turnEl.getAttribute('data-ve-uid') || '').trim();
                    if (rawVeUid) return rawVeUid;
                    return null;
                };

                const findActiveStreamingIndicator = (list, activeTurn, visibleFn) => {
                    for (const s of list || []) {
                        try {
                            const els = document.querySelectorAll(s);
                            for (const el of els) {
                                if (!el) continue;
                                if (el.closest && el.closest(COMPOSER_EXCLUDE_SELECTOR)) continue;
                                const selfStatus = (el.getAttribute && el.getAttribute('data-turn-status') || '').trim().toLowerCase();
                                if (TERMINAL_TURN_STATUSES.has(selfStatus)) continue;
                                let hasSelfFailureCard = false;
                                try {
                                    hasSelfFailureCard = !!(el.querySelector && el.querySelector(FAILURE_CARD_SELECTOR));
                                } catch (_) {}
                                if (hasSelfFailureCard) continue;
                                const turnContainer = (el.closest && el.closest(MODEL_RESPONSE_SELECTOR)) || null;
                                if (turnContainer) {
                                    if (isTerminalTurnEl(turnContainer)) continue;
                                    if (activeTurn && turnContainer !== activeTurn && !activeTurn.contains(turnContainer) && !turnContainer.contains(activeTurn)) {
                                        continue;
                                    }
                                }
                                if (visibleFn(el)) return el;
                            }
                        } catch (_) {}
                    }
                    return null;
                };
"#;

pub fn parse_turn_baseline_value(val: &Value) -> TurnBaseline {
    TurnBaseline {
        turn_count: val.get("turnCount").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        user_turn_count: val
            .get("userTurnCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        response_count: val
            .get("responseCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        last_turn_id: val
            .get("lastTurnId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        stop_visible: val
            .get("stopVisible")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        is_generating: val
            .get("isGenerating")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

pub fn build_read_turn_baseline_expr(selectors: &SelectorsConfig) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 || rect.height > 0;
                }};
                {turn_helper}
                let turnCount = 0;
                let lastTurnId = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            turnCount = els.length;
                            const last = els[els.length - 1];
                            lastTurnId = extractTurnId(last);
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                const userTurnSelectors = [
                    "user-query",
                    "[data-test-id='user-query']",
                    "[data-testid='user-query']",
                    "section[data-test-id='user-message']",
                    "section[data-testid='user-message']",
                    "[data-test-id='user-turn']",
                    "[data-testid='user-turn']",
                    ".user-query-container"
                ];
                let userTurnCount = 0;
                for (const s of userTurnSelectors) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            userTurnCount = els.length;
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
                let stopVisible = false;
                for (const s of cfg.stop_button || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        for (const el of els) {{
                            if (isVisible(el)) {{
                                stopVisible = true;
                                break;
                            }}
                        }}
                        if (stopVisible) break;
                    }} catch (_) {{}}
                }}
                const streamVisible = !!findActiveStreamingIndicator(cfg.streaming_indicators, null, isVisible);
                return {{
                    turnCount,
                    userTurnCount,
                    responseCount,
                    lastTurnId,
                    stopVisible,
                    isGenerating: !!(stopVisible || streamVisible)
                }};
            }})()"#,
        cfg = selectors_json,
        turn_helper = TURN_STATUS_AND_STREAMING_HELPER_JS,
    ))
}

pub fn build_probe_submit_state_expr(selectors: &SelectorsConfig) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    Ok(build_probe_submit_state_expr_from_json(&selectors_json))
}

fn build_probe_submit_state_expr_from_json(selectors_json: &str) -> String {
    format!(
        r#"(() => {{
                const cfg = {cfg};
                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 || rect.height > 0;
                }};
                const isVisibleBox = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                {turn_helper}
                let turnCount = 0;
                let lastTurnId = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            turnCount = els.length;
                            const last = els[els.length - 1];
                            lastTurnId = extractTurnId(last);
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                const userTurnSelectors = [
                    "user-query",
                    "[data-test-id='user-query']",
                    "[data-testid='user-query']",
                    "section[data-test-id='user-message']",
                    "section[data-testid='user-message']",
                    "[data-test-id='user-turn']",
                    "[data-testid='user-turn']",
                    ".user-query-container"
                ];
                let userTurnCount = 0;
                for (const s of userTurnSelectors) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            userTurnCount = els.length;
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
                let stopVisible = false;
                for (const s of cfg.stop_button || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        for (const el of els) {{
                            if (isVisible(el)) {{
                                stopVisible = true;
                                break;
                            }}
                        }}
                        if (stopVisible) break;
                    }} catch (_) {{}}
                }}
                const streamVisible = !!findActiveStreamingIndicator(cfg.streaming_indicators, null, isVisible);
                let composerTextNonEmpty = false;
                for (const s of cfg.prompt_input || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (el) {{
                            const raw = el.tagName === 'TEXTAREA'
                                ? (el.value || '')
                                : (el.innerText || el.textContent || '');
                            composerTextNonEmpty = raw.replace(/[\u200B\u00A0]/g, ' ').trim().length > 0;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                let attachmentPreviewCount = 0;
                for (const s of cfg.attachment_preview || []) {{
                    try {{
                        const n = document.querySelectorAll(s).length;
                        if (n > attachmentPreviewCount) attachmentPreviewCount = n;
                    }} catch (_) {{}}
                }}
                let sendEnabled = false;
                for (const s of cfg.send_button || []) {{
                    try {{
                        const el = document.querySelector(s);
                        if (
                            el
                            && isVisibleBox(el)
                            && !el.disabled
                            && el.getAttribute('disabled') === null
                            && (el.getAttribute('aria-disabled') || '').toLowerCase() !== 'true'
                        ) {{
                            sendEnabled = true;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                return {{
                    turnCount,
                    userTurnCount,
                    responseCount,
                    lastTurnId,
                    stopVisible,
                    isGenerating: !!(stopVisible || streamVisible),
                    composerTextNonEmpty,
                    attachmentPreviewCount,
                    sendEnabled
                }};
            }})()"#,
        cfg = selectors_json,
        turn_helper = TURN_STATUS_AND_STREAMING_HELPER_JS,
    )
}

pub fn build_capture_dom_snapshot_expr(
    selectors: &SelectorsConfig,
    baseline: &TurnBaseline,
) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    let last_turn_id_json =
        serde_json::to_string(&baseline.last_turn_id).map_err(|e| e.to_string())?;

    Ok(format!(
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

                {turn_helper}

                // 2. Locate NEWEST turn container (strictly newer than baseline!)
                let newTurn = null;
                let currentTurnId = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const turns = document.querySelectorAll(s);
                        if (turns.length > 0) {{
                            const candidate = turns[turns.length - 1];
                            const candId = extractTurnId(candidate);
                            if (turns.length > baseTurns || (candId && candId !== baseLastTurnId)) {{
                                newTurn = candidate;
                                currentTurnId = candId || ('turn-' + turns.length);
                            }}
                            break;
                        }}
                    }} catch (_) {{}}
                }}

                // 3. Generating, terminal failure & positive completion status
                // Assumption: GEMINI-A02 (see docs/ORCA_ASSUMPTIONS.md)
                const stopBtn = findFirstVisible(cfg.stop_button);
                const streamInd = findActiveStreamingIndicator(cfg.streaming_indicators, newTurn, isVisible);
                const newTurnStatus = newTurn ? (newTurn.getAttribute('data-turn-status') || '').trim() : '';
                const hasTurnStatusAttr = !!(newTurn && newTurn.hasAttribute('data-turn-status'));
                const statusLower = newTurnStatus.toLowerCase();
                const turnSettled = hasTurnStatusAttr && statusLower === 'settled';
                let failureCard = null;
                if (newTurn) {{
                    try {{ failureCard = newTurn.querySelector(FAILURE_CARD_SELECTOR); }} catch (_) {{}}
                }}
                const turnFailed = !!(newTurn && (statusLower === 'failed' || statusLower === 'error' || failureCard));
                const turnTerminal = !!(newTurn && (TERMINAL_TURN_STATUSES.has(statusLower) || turnFailed));
                const turnNotSettled = hasTurnStatusAttr && !turnTerminal;
                let turnError = null;
                if (turnFailed) {{
                    let msgEl = null;
                    try {{ msgEl = newTurn.querySelector(FAILURE_MSG_SELECTOR); }} catch (_) {{}}
                    const msgText = cleanText(msgEl);
                    const cardText = cleanText(failureCard);
                    turnError = msgText || cardText || 'Gemini Web turn failed';
                }}
                const bodyEl = newTurn
                    ? (newTurn.querySelector('[data-model-response-turn-id]')
                        || newTurn.querySelector('message-content .markdown')
                        || newTurn.querySelector('.markdown-main-panel')
                        || newTurn.querySelector('.markdown'))
                    : null;
                const awaitingBody = !!(newTurn && !bodyEl && !turnTerminal);
                const hasCompletionBar = !!(newTurn && findFirstVisible(cfg.completion_indicators, newTurn));
                const completionConfirmed = newTurn
                    ? (hasTurnStatusAttr ? (turnSettled && hasCompletionBar) : hasCompletionBar)
                    : null;
                const isGenerating = turnFailed ? !!stopBtn : !!(stopBtn || streamInd || turnNotSettled || awaitingBody);

                const mergeRequiredFirst = (configured, required) => {{
                    const out = [];
                    for (const s of configured || []) {{
                        if (s && !out.includes(s)) out.push(s);
                    }}
                    for (let i = (required || []).length - 1; i >= 0; i--) {{
                        const req = required[i];
                        if (req && !out.includes(req)) out.unshift(req);
                    }}
                    return out;
                }};

                // Always include both legacy and newer Angular thinking container/header/step selectors
                // even if an older user selectors.json override omitted them.
                const thinkingContainerSelectors = mergeRequiredFirst(
                    cfg.thinking_container,
                    [
                        "[data-testid='spark-thinking-steps']",
                        "[data-test-id='spark-thinking-steps']",
                        "spark-thinking-steps",
                        ".spark-thinking-container"
                    ]
                );
                const thinkingHeadingSelectors = mergeRequiredFirst(
                    cfg.thinking_heading,
                    [
                        "[data-testid='spark-thinking-steps-header']",
                        "[data-test-id='spark-thinking-steps-header']",
                        ".thinking-header"
                    ]
                );
                const stepSelectors = mergeRequiredFirst(
                    cfg.thinking_steps,
                    [
                        "[data-testid='spark-thinking-step']",
                        "[data-test-id='spark-thinking-step']",
                        ".steps-list .step-row",
                        ".step-row"
                    ]
                );
                const completeMarkersRaw = mergeRequiredFirst(
                    cfg.thinking_complete_markers,
                    ['Complete', 'Completed', '已完成', '完成']
                );
                const TOOL_ICON_NAMES = new Set(['build', 'handyman', 'construction', 'extension']);
                const COMPLETE_ICON_NAMES = new Set(['check_circle', 'check_circle_outline', 'task_alt']);
                const getStepIconNames = (el) => {{
                    const names = [];
                    if (!el || !el.querySelectorAll) return names;
                    for (const ic of el.querySelectorAll('mat-icon, .material-symbols-outlined, .google-symbols')) {{
                        const fi = (ic.getAttribute('fonticon') || '').trim().toLowerCase();
                        const dm = (ic.getAttribute('data-mat-icon-name') || '').trim().toLowerCase();
                        const tc = (ic.textContent || '').trim().toLowerCase();
                        if (fi) names.push(fi);
                        if (dm) names.push(dm);
                        if (tc && tc.length <= 32) names.push(tc);
                    }}
                    return names;
                }};

                // 4. Phase 1: Thinking / hidden tool timeline (strictly scoped to newTurn!)
                let thoughtHeading = null;
                const thoughtItems = [];
                let thoughtComplete = false;
                if (newTurn) {{
                    let thoughtRoot = null;
                    for (const s of thinkingContainerSelectors) {{
                        try {{
                            const els = newTurn.querySelectorAll(s);
                            if (els.length > 0) {{
                                thoughtRoot = els[els.length - 1];
                                break;
                            }}
                        }} catch (_) {{}}
                    }}

                    if (thoughtRoot) {{
                        for (const s of thinkingHeadingSelectors) {{
                            try {{
                                const h = thoughtRoot.querySelector(s);
                                if (h) {{
                                    if (h.classList && h.classList.contains('done')) {{
                                        thoughtComplete = true;
                                    }}
                                    const normalizeHeading = (raw) => (raw || '')
                                        .replace(/\b(?:keyboard_arrow_down|keyboard_arrow_up|expand_more|expand_less)\b/gi, '')
                                        .replace(/\s+/g, ' ')
                                        .trim();
                                    const t = normalizeHeading(cleanText(h))
                                        || normalizeHeading((h.getAttribute && h.getAttribute('aria-label')) || '');
                                    if (t) {{ thoughtHeading = t; break; }}
                                }}
                            }} catch (_) {{}}
                        }}

                        const completeMarkersLower = completeMarkersRaw
                            .map(m => (m || '').trim().toLowerCase())
                            .filter(Boolean);

                        let hasStructuredSteps = false;
                        let hasStructuredToolSteps = false;
                        for (const s of stepSelectors) {{
                            try {{
                                const steps = thoughtRoot.querySelectorAll(s);
                                if (steps.length > 0) {{
                                    for (const st of steps) {{
                                        const rawStepType = (st.getAttribute('data-step-type') || '').trim().toUpperCase();
                                        const iconNames = getStepIconNames(st);
                                        const hasToolIcon = iconNames.some(n => TOOL_ICON_NAMES.has(n));
                                        const hasCompleteIcon = iconNames.some(n => COMPLETE_ICON_NAMES.has(n));
                                        const isRowStep = !!(st.classList && st.classList.contains('step-row'));
                                        if (rawStepType || hasToolIcon || hasCompleteIcon || isRowStep) {{
                                            hasStructuredSteps = true;
                                        }}
                                        const stepTextEl = (st.querySelector && st.querySelector('.step-text')) || st;
                                        const t = cleanText(stepTextEl);
                                        const normalizedMarker = t.replace(/^[✓✔☑•\-–—\s]+/, '').trim().toLowerCase();
                                        if (
                                            rawStepType === 'COMPLETE'
                                            || hasCompleteIcon
                                            || (normalizedMarker && completeMarkersLower.includes(normalizedMarker))
                                        ) {{
                                            thoughtComplete = true;
                                            continue;
                                        }}
                                        if (!t) continue;
                                        if (rawStepType === 'TOOL_CALL' || hasToolIcon) {{
                                            hasStructuredToolSteps = true;
                                            thoughtItems.push(t.startsWith('[Tool] ') ? t : ('[Tool] ' + t));
                                        }} else {{
                                            thoughtItems.push(t);
                                        }}
                                    }}
                                    break;
                                }}
                            }} catch (_) {{}}
                        }}

                        // Legacy tool badges (only when Task-mode structured TOOL_CALL steps aren't present,
                        // preserving chronological interleaving for Task mode).
                        if (!hasStructuredToolSteps) {{
                            const badgeItems = [];
                            for (const s of cfg.thinking_tool_badges || []) {{
                                try {{
                                    const badges = thoughtRoot.querySelectorAll(s);
                                    for (const b of badges) {{
                                        if (b.closest("[data-testid='spark-thinking-step'], [data-test-id='spark-thinking-step'], .step-row")) continue;
                                        const t = cleanText(b);
                                        if (t) badgeItems.push('[Tool] ' + t);
                                    }}
                                }} catch (_) {{}}
                            }}
                            if (badgeItems.length > 0) {{
                                thoughtItems.unshift(...badgeItems);
                            }}
                        }}

                        if (!thoughtComplete && !hasStructuredSteps) {{
                            const fullThoughtText = cleanText(thoughtRoot);
                            for (const marker of completeMarkersRaw) {{
                                if (fullThoughtText.includes(marker)) {{
                                    thoughtComplete = true;
                                    break;
                                }}
                            }}
                        }}
                    }} else if (!bodyEl) {{
                        const pendingText = cleanText(newTurn);
                        if (pendingText && pendingText.length <= 120) {{
                            thoughtHeading = pendingText;
                        }}
                    }}
                }}

                // 5. Phase 2: Latest model response HTML & ordered top-level block HTMLs
                // Always exclude interactive/historical confirmation action cards from Phase 2
                // response extraction (cloned subtree only; live DOM stays intact for step 6!).
                const confirmationCardContainers = mergeRequiredFirst(
                    cfg.confirmation_card_containers,
                    [
                        "section[data-test-id='confirmation-action-card']",
                        "section[data-testid='confirmation-action-card']",
                        "[data-test-id='confirmation-action-card']",
                        "[data-testid='confirmation-action-card']",
                        "[data-test-id='gem-banner-description-slot']",
                        "[data-testid='gem-banner-description-slot']",
                        ".v2-body-content:has(.button-row)",
                        ".v2-body-content:has(.button-group)"
                    ]
                );
                const confirmationExcludeSelectors = [
                    ...confirmationCardContainers,
                    "[data-card-style='permission']",
                    "[data-card-style='draftApproval']",
                    "[data-test-id='confirmation-buttons-row']",
                    "[data-testid='confirmation-buttons-row']"
                ];
                const allResponseExcludeSelectors = [
                    ...(cfg.response_exclude_selectors || []),
                    "spark-thinking-steps",
                    ".spark-thinking-container",
                    ...confirmationExcludeSelectors
                ];
                const matchesAnySelector = (el, list) => {{
                    if (!el || !el.matches) return false;
                    for (const s of list) {{
                        try {{
                            if (el.matches(s)) return true;
                        }} catch (_) {{}}
                    }}
                    return false;
                }};
                const replyImageContainerSelectors = (cfg.reply_image_containers && cfg.reply_image_containers.length > 0)
                    ? cfg.reply_image_containers
                    : [
                        "[data-testid='image-media-container']",
                        "[data-test-id='image-media-container']",
                        "[data-stream-block$='_Image']",
                        "[data-stream-block$='_ImageGenerationOutput']",
                        "[data-stream-block$='_Carousel']",
                        "generated-image",
                        "single-image",
                        "image-carousel"
                    ];
                const replyImageContainerSelectorStr = replyImageContainerSelectors.join(', ');
                const generatedImageSelectorStr = "[data-stream-block$='_ImageGenerationOutput'], generated-image, [data-testid='generated-image'], [data-test-id='generated-image']";
                const isValidImageSrc = (src) => {{
                    const s = (src || '').trim().toLowerCase();
                    return s.startsWith('https://') || s.startsWith('http://') || s.startsWith('data:') || s.startsWith('blob:');
                }};
                const isOverlayActionButton = (btn) => {{
                    if (!btn) return false;
                    const tid = (btn.getAttribute('data-test-id') || btn.getAttribute('data-testid') || '').toLowerCase();
                    if (tid && /(edit|download|copy|more|menu|share|delete|close|prev|next|arrow|action)/.test(tid)) {{
                        return true;
                    }}
                    const aria = (btn.getAttribute('aria-label') || '').toLowerCase();
                    if (aria && /(edit image|download|more options|copy|share|delete|编辑|下载|更多)/.test(aria)) {{
                        return true;
                    }}
                    return false;
                }};
                const isTinyUiIconImg = (liveImg) => {{
                    if (!liveImg) return true;
                    const w = liveImg.naturalWidth || 0;
                    const h = liveImg.naturalHeight || 0;
                    if (liveImg.complete && w > 0 && h > 0 && w <= 36 && h <= 36) return true;
                    const rect = liveImg.getBoundingClientRect ? liveImg.getBoundingClientRect() : {{ width: 0, height: 0 }};
                    if (rect.width > 0 && rect.height > 0 && rect.width <= 36 && rect.height <= 36) return true;
                    const cls = (liveImg.className && typeof liveImg.className === 'string') ? liveImg.className.toLowerCase() : '';
                    const alt = (liveImg.getAttribute('alt') || '').toLowerCase();
                    if (/(avatar|favicon|icon|logo)/.test(cls) || /(avatar|favicon)/.test(alt)) return true;
                    return false;
                }};
                const stripExcluded = (el) => {{
                    if (!el || matchesAnySelector(el, allResponseExcludeSelectors)) {{
                        return document.createElement('div');
                    }}
                    const liveImgs = Array.from(el.querySelectorAll('img'));
                    const clone = el.cloneNode(true);
                    const cloneImgs = Array.from(clone.querySelectorAll('img'));
                    const pairLen = Math.min(liveImgs.length, cloneImgs.length);
                    for (let i = 0; i < pairLen; i++) {{
                        const liveImg = liveImgs[i];
                        const cImg = cloneImgs[i];
                        const inExcludedAncestor = allResponseExcludeSelectors.some(sel => {{
                            if (sel === 'button') return false;
                            try {{ return !!liveImg.closest(sel); }} catch (_) {{ return false; }}
                        }});
                        if (inExcludedAncestor) continue;
                        let inReplyContainer = false;
                        try {{ inReplyContainer = !!liveImg.closest(replyImageContainerSelectorStr); }} catch (_) {{}}
                        if (!inReplyContainer && isTinyUiIconImg(liveImg)) {{
                            cImg.setAttribute('data-gwa-omit', '1');
                            continue;
                        }}
                        const parentBtn = liveImg.closest('button');
                        if (parentBtn && isOverlayActionButton(parentBtn)) {{
                            cImg.setAttribute('data-gwa-omit', '1');
                            continue;
                        }}
                        const rawSrc = (liveImg.currentSrc || liveImg.getAttribute('src') || liveImg.src || '').trim();
                        if (!isValidImageSrc(rawSrc)) {{
                            cImg.setAttribute('data-gwa-reply-img', '1');
                            cImg.setAttribute('data-gwa-loaded', '0');
                            cImg.setAttribute('data-gwa-w', '0');
                            cImg.setAttribute('data-gwa-h', '0');
                            continue;
                        }}
                        let isGenerated = false;
                        try {{ isGenerated = !!liveImg.closest(generatedImageSelectorStr); }} catch (_) {{}}
                        const w = liveImg.naturalWidth || 0;
                        const h = liveImg.naturalHeight || 0;
                        const loaded = !!(liveImg.complete && w > 0 && h > 0);
                        cImg.setAttribute('src', rawSrc);
                        cImg.setAttribute('data-gwa-reply-img', '1');
                        if (isGenerated) cImg.setAttribute('data-gwa-generated', '1');
                        cImg.setAttribute('data-gwa-loaded', loaded ? '1' : '0');
                        cImg.setAttribute('data-gwa-w', String(w));
                        cImg.setAttribute('data-gwa-h', String(h));
                    }}

                    // Unwrap reply image wrapper <button>s BEFORE stripping excluded <button> chrome
                    // (e.g. <div data-testid="image-media-container"><button><img ...></button></div>).
                    // Strictly scoped to replyImageContainerSelectorStr so non-reply buttons
                    // containing <img>s and overlay action buttons remain stripped!
                    Array.from(clone.querySelectorAll('button')).forEach(btn => {{
                        if (isOverlayActionButton(btn)) return;
                        let inReplyContainer = false;
                        try {{ inReplyContainer = !!btn.closest(replyImageContainerSelectorStr); }} catch (_) {{}}
                        if (!inReplyContainer) return;
                        const replyImgs = Array.from(btn.querySelectorAll('img[data-gwa-reply-img="1"]'));
                        if (replyImgs.length === 0) return;
                        const textOnly = (btn.textContent || '').replace(/\s+/g, '').trim();
                        if (textOnly.length > 0) return;
                        const frag = document.createDocumentFragment();
                        for (const img of replyImgs) frag.appendChild(img);
                        btn.replaceWith(frag);
                    }});

                    for (const ex of allResponseExcludeSelectors) {{
                        try {{
                            clone.querySelectorAll(ex).forEach(n => n.remove());
                        }} catch (_) {{}}
                    }}
                    clone.querySelectorAll('img[data-gwa-omit="1"]').forEach(n => n.remove());
                    return clone;
                }};
                const blockHasPendingMedia = (node) => {{
                    if (!node) return false;
                    let hasImgContainer = false;
                    try {{
                        hasImgContainer = (node.matches && node.matches(replyImageContainerSelectorStr))
                            || !!node.querySelector(replyImageContainerSelectorStr);
                    }} catch (_) {{}}
                    const replyImgs = Array.from(node.querySelectorAll('img[data-gwa-reply-img="1"]'));
                    if (hasImgContainer && replyImgs.length === 0) {{
                        return true;
                    }}
                    for (const img of replyImgs) {{
                        if (img.getAttribute('data-gwa-loaded') !== '1') return true;
                        const src = (img.getAttribute('src') || '').trim();
                        if (!isValidImageSrc(src)) return true;
                    }}
                    return false;
                }};
                const hasMeaningfulContent = (node) => {{
                    if (!node) return false;
                    const text = (node.innerText || node.textContent || '').trim();
                    return text.length > 0 || !!node.querySelector('hr, img[data-gwa-reply-img="1"], img[src], [data-math], math');
                }};
                const collectReplyImages = (node) => {{
                    if (!node) return [];
                    const out = [];
                    const seen = new Set();
                    for (const img of Array.from(node.querySelectorAll('img[data-gwa-reply-img="1"]'))) {{
                        const src = (img.getAttribute('src') || '').trim();
                        if (!isValidImageSrc(src)) continue;
                        const alt = (img.getAttribute('alt') || '').trim();
                        const loaded = img.getAttribute('data-gwa-loaded') === '1';
                        const w = parseInt(img.getAttribute('data-gwa-w') || '0', 10) || 0;
                        const h = parseInt(img.getAttribute('data-gwa-h') || '0', 10) || 0;
                        const isGenerated = img.getAttribute('data-gwa-generated') === '1';
                        const key = src + '|' + (loaded ? '1' : '0');
                        if (seen.has(key)) continue;
                        seen.add(key);
                        out.push({{
                            src,
                            alt,
                            isGenerated,
                            complete: loaded,
                            naturalWidth: w,
                            naturalHeight: h
                        }});
                    }}
                    return out;
                }};
                const extractCleanBlocksFromClone = (clone) => {{
                    if (!clone) return {{ blocks: [], pendingFlags: [] }};
                    const leafTags = new Set([
                        'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
                        'ul', 'ol', 'table', 'pre', 'blockquote', 'hr', 'code-block',
                        'generated-image', 'single-image', 'image-carousel', 'figure'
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
                        const testId = (node.getAttribute('data-testid') || node.getAttribute('data-test-id') || '').toLowerCase();
                        const streamBlock = node.getAttribute('data-stream-block') || '';
                        if (
                            leafTags.has(tag)
                            || node.classList.contains('code-block')
                            || testId === 'code-block'
                            || testId === 'image-media-container'
                            || streamBlock.endsWith('_Code')
                            || streamBlock.endsWith('_LatexBlock')
                            || streamBlock.endsWith('_Image')
                            || streamBlock.endsWith('_ImageGenerationOutput')
                            || streamBlock.endsWith('_Carousel')
                            || (tag === 'div' && (node.hasAttribute('data-math') || node.classList.contains('math-block')))
                        ) {{
                            return true;
                        }}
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
                    const pendingFlags = [];
                    for (const child of Array.from(container.children)) {{
                        if (matchesAnySelector(child, allResponseExcludeSelectors)) continue;
                        const pending = blockHasPendingMedia(child);
                        const html = (child.outerHTML || '').trim();
                        if (html && (hasMeaningfulContent(child) || pending)) {{
                            blocks.push(html);
                            pendingFlags.push(pending);
                        }}
                    }}
                    const rootPending = blockHasPendingMedia(clone);
                    if (blocks.length === 0 && (hasMeaningfulContent(clone) || rootPending)) {{
                        const fallback = (clone.innerHTML || '').trim();
                        if (fallback) {{
                            blocks.push(fallback);
                            pendingFlags.push(rootPending);
                        }}
                    }}
                    return {{ blocks, pendingFlags }};
                }};

                let responseHtml = '';
                let responseBlocksHtml = [];
                let responseBlocksPendingMedia = [];
                let hasPendingMedia = false;
                let replyImages = [];
                let targetResponseEl = null;
                if (bodyEl) {{
                    targetResponseEl = bodyEl;
                }} else if (!newTurn) {{
                    for (const s of cfg.response_containers || []) {{
                        try {{
                            const els = document.querySelectorAll(s);
                            if (els.length > baseResponses) {{
                                targetResponseEl = els[els.length - 1];
                                break;
                            }}
                        }} catch (_) {{}}
                    }}
                }}
                if (targetResponseEl) {{
                    const cleanedClone = stripExcluded(targetResponseEl);
                    hasPendingMedia = blockHasPendingMedia(cleanedClone);
                    replyImages = collectReplyImages(cleanedClone);
                    responseHtml = (hasMeaningfulContent(cleanedClone) || hasPendingMedia)
                        ? (cleanedClone.innerHTML || '')
                        : '';
                    const extracted = extractCleanBlocksFromClone(cleanedClone);
                    responseBlocksHtml = extracted.blocks;
                    responseBlocksPendingMedia = extracted.pendingFlags;
                    if (!hasPendingMedia && responseBlocksPendingMedia.some(Boolean)) {{
                        hasPendingMedia = true;
                    }}
                }}

                // 6. Active confirmation card detection (strictly inside latest newTurn!)
                const isEnabledVisibleButton = (btn) => {{
                    if (!btn || !isVisible(btn)) return false;
                    if (btn.disabled) return false;
                    if (btn.getAttribute('disabled') !== null) return false;
                    if ((btn.getAttribute('aria-disabled') || '').toLowerCase() === 'true') return false;
                    const dataDis = btn.getAttribute('data-disabled');
                    if (dataDis !== null && dataDis.toLowerCase() !== 'false') return false;
                    return true;
                }};
                const isConfirmationExcluded = (el) => {{
                    if (!el) return true;
                    for (const s of cfg.confirmation_exclude_containers || []) {{
                        try {{ if (el.closest(s)) return true; }} catch (_) {{}}
                    }}
                    for (const s of thinkingContainerSelectors) {{
                        try {{ if (el.closest(s)) return true; }} catch (_) {{}}
                    }}
                    return false;
                }};
                const matchesConfirmOrCancel = (text, labels) => {{
                    const cleaned = (text || '').replace(/\s+/g, ' ').trim();
                    if (!cleaned || cleaned.length > 32) return false;
                    const lower = cleaned.toLowerCase();
                    for (const raw of labels || []) {{
                        const label = (raw || '').replace(/\s+/g, ' ').trim().toLowerCase();
                        if (!label) continue;
                        if (lower === label) return true;
                        if (/^[\x00-\x7f]+$/.test(label)) {{
                            if (lower.startsWith(label)) {{
                                const ch = lower.charAt(label.length);
                                if (ch === ' ' || ch === '(' || ch === '-') return true;
                            }}
                        }} else if (lower.startsWith(label) && cleaned.length <= 12) {{
                            return true;
                        }}
                    }}
                    return false;
                }};
                const matchesButtonSelectors = (btn, list) => (list || []).some(sel => {{
                    try {{ return btn.matches(sel); }} catch (_) {{ return false; }}
                }});
                const buildCardPayload = (container, confirmBtn, cancelBtn, allowAlwaysBtn, cardIndex) => {{
                    let title = '';
                    for (const s of cfg.confirmation_card_titles || []) {{
                        try {{
                            const h = container.querySelector(s);
                            if (h) {{
                                const t = cleanText(h);
                                if (t) {{ title = t; break; }}
                            }}
                        }} catch (_) {{}}
                    }}
                    if (!title) title = 'Gemini Web Confirmation';

                    let summaryHtml = '';
                    let summaryText = '';
                    for (const s of cfg.confirmation_card_bodies || []) {{
                        try {{
                            const b = container.querySelector(s);
                            if (b) {{
                                const bodyClone = b.cloneNode(true);
                                bodyClone.querySelectorAll('[aria-hidden="true"], mat-icon, svg').forEach(n => n.remove());
                                summaryHtml = bodyClone.innerHTML || '';
                                summaryText = (bodyClone.innerText || bodyClone.textContent || '').trim();
                                if (summaryText || summaryHtml) break;
                            }}
                        }} catch (_) {{}}
                    }}
                    if (!summaryText && !summaryHtml) {{
                        const clone = container.cloneNode(true);
                        clone.querySelectorAll('button, gem-button, .button-row, .button-group, [aria-hidden="true"], mat-icon, svg').forEach(n => n.remove());
                        for (const s of cfg.confirmation_card_titles || []) {{
                            try {{ clone.querySelectorAll(s).forEach(n => n.remove()); }} catch (_) {{}}
                        }}
                        summaryHtml = clone.innerHTML || '';
                        summaryText = (clone.innerText || clone.textContent || '').trim();
                    }}
                    return {{
                        title,
                        summaryHtml,
                        summaryText,
                        confirmLabel: cleanText(confirmBtn),
                        cancelLabel: cleanText(cancelBtn),
                        allowAlwaysLabel: allowAlwaysBtn ? cleanText(allowAlwaysBtn) : null,
                        confirmTestId: confirmBtn.getAttribute('data-test-id') || confirmBtn.getAttribute('data-testid') || null,
                        cancelTestId: cancelBtn.getAttribute('data-test-id') || cancelBtn.getAttribute('data-testid') || null,
                        allowAlwaysTestId: allowAlwaysBtn ? (allowAlwaysBtn.getAttribute('data-test-id') || allowAlwaysBtn.getAttribute('data-testid') || null) : null,
                        cardIndex: typeof cardIndex === 'number' ? cardIndex : null
                    }};
                }};

                let activeConfirmationCard = null;
                if (newTurn) {{
                    // Pass 1: Explicit confirmation action card containers (newest first, preserving DOM cardIndex)
                    for (const s of confirmationCardContainers) {{
                        try {{
                            const allCards = Array.from(newTurn.querySelectorAll(s));
                            for (let idx = allCards.length - 1; idx >= 0; idx--) {{
                                const cardEl = allCards[idx];
                                if (isConfirmationExcluded(cardEl) || !isVisible(cardEl)) continue;
                                const btns = Array.from(cardEl.querySelectorAll('button')).filter(isEnabledVisibleButton);
                                let confirmBtn = null;
                                let allowAlwaysBtn = null;
                                let cancelBtn = null;
                                for (const b of btns) {{
                                    const txt = cleanText(b);
                                    // Strict priority: 1. Cancel -> 2. Allow Always -> 3. Confirm -> 4. Explicit-card test-id fallback
                                    const isX = matchesConfirmOrCancel(txt, cfg.confirmation_cancel_labels);
                                    const isAA = !isX && (
                                        matchesConfirmOrCancel(txt, cfg.confirmation_allow_always_labels)
                                        || matchesButtonSelectors(b, cfg.confirmation_allow_always_buttons)
                                    );
                                    const isC = !isX && !isAA && matchesConfirmOrCancel(txt, cfg.confirmation_confirm_labels);
                                    if (isX) {{
                                        if (!cancelBtn) cancelBtn = b;
                                    }} else if (isAA) {{
                                        if (!allowAlwaysBtn) allowAlwaysBtn = b;
                                    }} else if (isC) {{
                                        if (!confirmBtn) confirmBtn = b;
                                    }} else if (matchesButtonSelectors(b, cfg.confirmation_confirm_buttons)) {{
                                        if (!confirmBtn) confirmBtn = b;
                                    }} else if (matchesButtonSelectors(b, cfg.confirmation_cancel_buttons)) {{
                                        if (!cancelBtn) cancelBtn = b;
                                    }}
                                }}
                                if (confirmBtn && cancelBtn && confirmBtn !== cancelBtn) {{
                                    activeConfirmationCard = buildCardPayload(cardEl, confirmBtn, cancelBtn, allowAlwaysBtn, idx);
                                    break;
                                }}
                            }}
                        }} catch (_) {{}}
                        if (activeConfirmationCard) break;
                    }}

                    // Pass 2: Generic card/action container fallback (strictly requires BOTH enabled confirm + cancel buttons)
                    if (!activeConfirmationCard) {{
                        const allBtns = Array.from(newTurn.querySelectorAll('button')).filter(
                            b => !isConfirmationExcluded(b) && isEnabledVisibleButton(b)
                        );
                        const cancels = allBtns.filter(b => matchesConfirmOrCancel(cleanText(b), cfg.confirmation_cancel_labels));
                        const cancelSet = new Set(cancels);
                        const allowAlwaysList = allBtns.filter(b => !cancelSet.has(b) && matchesConfirmOrCancel(cleanText(b), cfg.confirmation_allow_always_labels));
                        const allowAlwaysSet = new Set(allowAlwaysList);
                        const confirms = allBtns.filter(b => !cancelSet.has(b) && !allowAlwaysSet.has(b) && matchesConfirmOrCancel(cleanText(b), cfg.confirmation_confirm_labels));
                        for (let ci = confirms.length - 1; ci >= 0 && !activeConfirmationCard; ci--) {{
                            const cb = confirms[ci];
                            for (let xi = cancels.length - 1; xi >= 0; xi--) {{
                                const xb = cancels[xi];
                                if (cb === xb) continue;
                                let lca = cb.parentElement;
                                let foundLca = null;
                                for (let depth = 0; depth < 6 && lca && lca !== newTurn; depth++) {{
                                    if (lca.contains(xb)) {{ foundLca = lca; break; }}
                                    lca = lca.parentElement;
                                }}
                                if (foundLca) {{
                                    let cardRoot = foundLca;
                                    let walk = foundLca;
                                    for (let up = 0; up < 3 && walk && walk.parentElement && walk.parentElement !== newTurn; up++) {{
                                        const tag = (walk.tagName || '').toLowerCase();
                                        const role = (walk.getAttribute('role') || '').toLowerCase();
                                        if (tag === 'section' || tag === 'article' || role === 'dialog' || role === 'region' || walk.querySelector('h2, h3, h4')) {{
                                            cardRoot = walk;
                                            break;
                                        }}
                                        walk = walk.parentElement;
                                        cardRoot = walk;
                                    }}
                                    const aaBtn = allowAlwaysList.find(b => b !== cb && b !== xb && cardRoot.contains(b)) || null;
                                    activeConfirmationCard = buildCardPayload(cardRoot, cb, xb, aaBtn, ci);
                                    break;
                                }}
                            }}
                        }}
                    }}
                }}

                return {{
                    url,
                    authBlocked,
                    isGenerating,
                    completionConfirmed,
                    turnId: currentTurnId,
                    thoughtHeading,
                    thoughtItems,
                    thoughtComplete,
                    responseHtml,
                    responseBlocksHtml,
                    responseBlocksPendingMedia,
                    hasPendingMedia,
                    replyImages,
                    activeConfirmationCard,
                    turnError
                }};
            }})()"#,
            cfg = selectors_json,
            base_turns = baseline.turn_count,
            base_responses = baseline.response_count,
            base_last_id = last_turn_id_json,
            turn_helper = TURN_STATUS_AND_STREAMING_HELPER_JS,
        ))
}

/// Resolve newly loaded reply images from a DOM snapshot with full Orca Desktop & Mobile
/// compatibility:
/// - Static raster images `<= 2.5 MiB`: cached to `media/` and emitted as `file:///` Markdown.
/// - Static raster images `> 2.5 MiB` (up to `10 MiB` raw fetch): compressed in Chrome canvas
///   to `<= 2.5 MiB` WebP and cached to `media/`; if compression fails/times out and original is
///   `<= 8 MiB`, fails open by caching original bytes so Desktop never regresses; if `> 8 MiB`,
///   skips cleanly.
/// - Animated GIF/WebP `<= 2.8 MiB`: cached to `media/` and emitted as `file:///` Markdown.
/// - Animated GIF/WebP `> 2.8 MiB` and `<= 10 MiB`: emitted once per unique SHA-256 per turn
///   as `CaptureEvent::MediaAttachment` (ACP `tool_call` + `tool_call_update`) and omitted from
///   Markdown `file:///` links while preserving any sibling caption.
///
/// Returns `(newly_resolved_count, newly_emitted_attachments_count)`.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_reply_images<F>(
    conn: &mut CdpConnection,
    main_frame_id: &mut Option<String>,
    media_cache: &MediaCache,
    reply_images: &[ReplyImageDescriptor],
    resolved: &mut HashMap<String, ImageFetchOutcome>,
    emitted_attachment_hashes: &mut HashSet<String>,
    cancel_rx: &mut watch::Receiver<bool>,
    mut on_event: F,
) -> Result<(usize, usize), GeminiError>
where
    F: FnMut(CaptureEvent),
{
    let mut newly_resolved = 0usize;
    let mut newly_attached = 0usize;

    for desc in reply_images {
        if *cancel_rx.borrow() {
            return Err(GeminiError::Cancelled);
        }
        if !desc.complete || desc.natural_width == 0 || desc.natural_height == 0 {
            continue;
        }
        let src = desc.src.trim();
        if src.is_empty() || resolved.contains_key(src) {
            continue;
        }

        let outcome = fetch_and_process_single_image(
            conn,
            main_frame_id,
            media_cache,
            desc,
            emitted_attachment_hashes,
            cancel_rx,
            &mut on_event,
        )
        .await;

        match outcome {
            Ok(ImageFetchOutcome::Cached(file_uri)) => {
                resolved.insert(src.to_string(), ImageFetchOutcome::Cached(file_uri));
                newly_resolved += 1;
            }
            Ok(ImageFetchOutcome::AttachmentEmitted) => {
                resolved.insert(src.to_string(), ImageFetchOutcome::AttachmentEmitted);
                newly_resolved += 1;
                newly_attached += 1;
            }
            Ok(ImageFetchOutcome::Failed) => {
                resolved.insert(src.to_string(), ImageFetchOutcome::Failed);
            }
            Err(GeminiError::Cancelled) => return Err(GeminiError::Cancelled),
            Err(err) => {
                eprintln!(
                    "[gemini-web-acp] warning: failed to cache reply image ({}): {}",
                    summarize_image_url_for_log(src),
                    err
                );
                resolved.insert(src.to_string(), ImageFetchOutcome::Failed);
            }
        }
    }

    Ok((newly_resolved, newly_attached))
}

async fn fetch_single_image_raw_bytes(
    conn: &mut CdpConnection,
    main_frame_id: &mut Option<String>,
    src: &str,
    max_bytes: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(Vec<u8>, Option<String>), GeminiError> {
    let lower = src.to_ascii_lowercase();
    if lower.starts_with("data:") {
        return decode_data_image_url(src, max_bytes).map_err(GeminiError::Transport);
    }

    if lower.starts_with("http://") || lower.starts_with("https://") {
        let frame_id = match main_frame_id {
            Some(fid) => fid.clone(),
            None => {
                let fid = conn
                    .main_frame_id()
                    .await
                    .map_err(GeminiError::Transport)?;
                *main_frame_id = Some(fid.clone());
                fid
            }
        };
        let loaded = tokio::select! {
            res = tokio::time::timeout(
                PER_IMAGE_FETCH_TIMEOUT,
                conn.load_network_resource(&frame_id, src, max_bytes)
            ) => {
                res.map_err(|_| GeminiError::Transport("Timed out loading image resource via CDP".to_string()))?
                    .map_err(GeminiError::Transport)?
            }
            changed = cancel_rx.changed() => {
                if changed.is_ok() && *cancel_rx.borrow() {
                    return Err(GeminiError::Cancelled);
                }
                return Err(GeminiError::Transport("Cancelled during image load".to_string()));
            }
        };
        return Ok((loaded.bytes, loaded.content_type));
    }

    if lower.starts_with("blob:") {
        // Try CDP Network.loadNetworkResource first; fall back to same-origin in-page fetch(blob:)
        if let Ok(fid) = match main_frame_id {
            Some(fid) => Ok(fid.clone()),
            None => conn.main_frame_id().await.inspect(|f| {
                *main_frame_id = Some(f.clone());
            }),
        } {
            if let Ok(Ok(loaded)) = tokio::time::timeout(
                PER_IMAGE_FETCH_TIMEOUT,
                conn.load_network_resource(&fid, src, max_bytes),
            )
            .await
            {
                return Ok((loaded.bytes, loaded.content_type));
            }
        }
        return fetch_blob_image_via_page(conn, src, max_bytes)
            .await
            .map_err(GeminiError::Transport);
    }

    Err(GeminiError::Transport(
        "Unsupported reply image URL scheme".to_string(),
    ))
}

async fn fetch_and_process_single_image<F>(
    conn: &mut CdpConnection,
    main_frame_id: &mut Option<String>,
    media_cache: &MediaCache,
    desc: &ReplyImageDescriptor,
    emitted_attachment_hashes: &mut HashSet<String>,
    cancel_rx: &mut watch::Receiver<bool>,
    on_event: &mut F,
) -> Result<ImageFetchOutcome, GeminiError>
where
    F: FnMut(CaptureEvent),
{
    let src = desc.src.trim();
    let (bytes, content_type) = fetch_single_image_raw_bytes(
        conn,
        main_frame_id,
        src,
        MAX_ANIMATED_ATTACHMENT_BYTES,
        cancel_rx,
    )
    .await?;

    let ext = detect_image_extension(&bytes, content_type.as_deref()).ok_or_else(|| {
        GeminiError::Transport(format!(
            "Unsupported or non-image payload (content-type={:?}, len={})",
            content_type,
            bytes.len()
        ))
    })?;
    let canonical_mime = mime_for_image_extension(ext);

    if is_animated_image(&bytes, canonical_mime) {
        if bytes.len() <= MOBILE_SAFE_ANIMATED_FILE_BYTES {
            let cached = media_cache
                .store_image(&bytes, Some(canonical_mime))
                .map_err(GeminiError::Transport)?;
            return Ok(ImageFetchOutcome::Cached(cached.file_uri));
        }

        // Oversized animated GIF/WebP (> 2.8 MiB and <= 10 MiB): deliver via ACP tool_call
        // attachment so Orca stores it in agent-session-attachments (Mobile 10 MiB chunked read).
        let sha256 = sha256_hex(&bytes);
        if emitted_attachment_hashes.insert(sha256) {
            let id = format!("media-{}", Uuid::new_v4().simple());
            let title = build_animated_attachment_title(&desc.alt, desc.is_generated);
            let base64_data = encode_base64(&bytes);
            eprintln!(
                "[gemini-web-acp] emitting ACP media attachment '{}' ({}, {} bytes) for mobile-safe animated delivery",
                title,
                canonical_mime,
                bytes.len()
            );
            on_event(CaptureEvent::MediaAttachment {
                id,
                title,
                mime_type: canonical_mime.to_string(),
                base64_data,
            });
        }
        return Ok(ImageFetchOutcome::AttachmentEmitted);
    }

    // Static raster image (png, jpg, non-animated webp, single-frame gif)
    if bytes.len() <= MOBILE_SAFE_STATIC_IMAGE_BYTES {
        let cached = media_cache
            .store_image(&bytes, Some(canonical_mime))
            .map_err(GeminiError::Transport)?;
        return Ok(ImageFetchOutcome::Cached(cached.file_uri));
    }

    // Static image > 2.5 MiB: compress inside Chrome CDP canvas to mobile-safe WebP <= 2.5 MiB
    let compress_res = tokio::select! {
        res = tokio::time::timeout(
            PER_IMAGE_COMPRESS_TIMEOUT,
            conn.compress_static_image_to_webp(&bytes, canonical_mime, MOBILE_SAFE_STATIC_IMAGE_BYTES)
        ) => {
            match res {
                Ok(inner) => inner,
                Err(_) => Err("Timed out compressing static image via Chrome canvas".to_string()),
            }
        }
        changed = cancel_rx.changed() => {
            if changed.is_ok() && *cancel_rx.borrow() {
                return Err(GeminiError::Cancelled);
            }
            Err("Cancelled during image compression".to_string())
        }
    };

    match compress_res {
        Ok(compressed_webp) => {
            eprintln!(
                "[gemini-web-acp] compressed static reply image ({}) from {} bytes -> {} bytes WebP for mobile compatibility",
                summarize_image_url_for_log(src),
                bytes.len(),
                compressed_webp.len()
            );
            let cached = media_cache
                .store_image(&compressed_webp, Some("image/webp"))
                .map_err(GeminiError::Transport)?;
            Ok(ImageFetchOutcome::Cached(cached.file_uri))
        }
        Err(compress_err) => {
            if bytes.len() <= MAX_STATIC_IMAGE_BYTES {
                // Fail-open guarantee: keep Desktop rendering intact by caching original <= 8 MiB
                eprintln!(
                    "[gemini-web-acp] warning: static image compression failed ({}); failing open with original {} bytes",
                    compress_err,
                    bytes.len()
                );
                let cached = media_cache
                    .store_image(&bytes, Some(canonical_mime))
                    .map_err(GeminiError::Transport)?;
                Ok(ImageFetchOutcome::Cached(cached.file_uri))
            } else {
                Err(GeminiError::Transport(format!(
                    "Static image ({} bytes) exceeds 8 MiB cap and compression failed: {}",
                    bytes.len(),
                    compress_err
                )))
            }
        }
    }
}

async fn fetch_blob_image_via_page(
    conn: &mut CdpConnection,
    blob_url: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    let url_json = serde_json::to_string(blob_url).map_err(|e| e.to_string())?;
    let expr = format!(
        r#"(async () => {{
            const resp = await fetch({url});
            if (!resp.ok) return {{ error: 'HTTP ' + resp.status }};
            const ct = resp.headers.get('content-type') || '';
            const buf = await resp.arrayBuffer();
            if (buf.byteLength > {max_bytes}) return {{ error: 'Blob image exceeds size cap (' + buf.byteLength + ' bytes)' }};
            const bytes = new Uint8Array(buf);
            let binary = '';
            const step = 0x8000;
            for (let i = 0; i < bytes.length; i += step) {{
                binary += String.fromCharCode.apply(null, bytes.subarray(i, i + step));
            }}
            return {{ contentType: ct, base64: btoa(binary) }};
        }})()"#,
        url = url_json,
        max_bytes = max_bytes
    );
    let val = tokio::time::timeout(PER_IMAGE_FETCH_TIMEOUT, conn.evaluate_json(&expr))
        .await
        .map_err(|_| "Timed out fetching blob: image in page".to_string())??;
    if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    let b64 = val
        .get("base64")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "In-page blob: fetch did not return base64 data".to_string())?;
    let bytes = crate::acp::decode_base64(b64)?;
    if bytes.len() > max_bytes {
        return Err(format!("Blob image size {} exceeds {} byte limit", bytes.len(), max_bytes));
    }
    let content_type = val
        .get("contentType")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    Ok((bytes, content_type))
}

fn summarize_image_url_for_log(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("data:") {
        let prefix: String = trimmed.chars().take(40).collect();
        return format!("{}...", prefix);
    }
    if let Some(q) = trimmed.find('?') {
        let base = &trimmed[..q];
        let truncated: String = base.chars().take(80).collect();
        return format!("{}?...", truncated);
    }
    let truncated: String = trimmed.chars().take(80).collect();
    if trimmed.chars().count() > 80 {
        format!("{}...", truncated)
    } else {
        truncated
    }
}

/// Rewrite `<img ... src="...">` tags inside `snapshot.response_html` and
/// `snapshot.response_blocks_html` using per-turn resolved cache outcomes:
/// - `Cached(file_uri)` replaces `src` with the HTML-escaped local `file:///` URI;
/// - `Failed` removes the broken `<img>` tag completely while preserving sibling captions.
pub fn rewrite_snapshot_reply_images(
    snapshot: &mut DomSnapshot,
    resolved: &HashMap<String, ImageFetchOutcome>,
) {
    if resolved.is_empty() {
        return;
    }
    if !snapshot.response_html.is_empty() {
        snapshot.response_html = rewrite_html_img_sources(&snapshot.response_html, resolved);
    }
    for block in &mut snapshot.response_blocks_html {
        if block.contains("<img") || block.contains("<IMG") {
            *block = rewrite_html_img_sources(block, resolved);
        }
    }
}

/// Pure helper: rewrites `<img ...>` tags in an HTML snippet according to `resolved`.
/// Handles HTML entity escaping in `src` (e.g. `&amp;`) and both single/double quotes.
pub fn rewrite_html_img_sources(
    html: &str,
    resolved: &HashMap<String, ImageFetchOutcome>,
) -> String {
    if resolved.is_empty() || (!html.contains("<img") && !html.contains("<IMG")) {
        return html.to_string();
    }

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;

    while cursor < len {
        if bytes[cursor] == b'<'
            && cursor + 4 <= len
            && html[cursor + 1..cursor + 4].eq_ignore_ascii_case("img")
            && (cursor + 4 == len
                || matches!(
                    bytes[cursor + 4],
                    b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>'
                ))
        {
            if let Some(tag_end) = find_html_tag_end(html, cursor) {
                let tag_str = &html[cursor..=tag_end];
                if let Some((val_start, val_end, quote)) = find_src_attr_value_span(tag_str) {
                    let raw_src = &tag_str[val_start..val_end];
                    let decoded_src = decode_entities(raw_src).trim().to_string();
                    if let Some(outcome) = resolved.get(&decoded_src) {
                        match outcome {
                            ImageFetchOutcome::Cached(file_uri) => {
                                let escaped = html_escape_attr_value(file_uri);
                                out.push_str(&tag_str[..val_start]);
                                if quote.is_none() {
                                    out.push('"');
                                    out.push_str(&escaped);
                                    out.push('"');
                                } else {
                                    out.push_str(&escaped);
                                }
                                out.push_str(&tag_str[val_end..]);
                            }
                            ImageFetchOutcome::AttachmentEmitted | ImageFetchOutcome::Failed => {
                                // Gracefully omit the <img> (either already delivered as an ACP
                                // media attachment or failed to fetch) while leaving sibling
                                // caption/text intact.
                            }
                        }
                        cursor = tag_end + 1;
                        continue;
                    }
                }
                out.push_str(tag_str);
                cursor = tag_end + 1;
                continue;
            }
        }
        let ch = html[cursor..].chars().next().unwrap();
        out.push(ch);
        cursor += ch.len_utf8();
    }

    out
}

fn find_html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

fn find_src_attr_value_span(tag: &str) -> Option<(usize, usize, Option<u8>)> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 4usize; // skip `<img`

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let val_end = i;
                if i < len {
                    i += 1;
                }
                if name.eq_ignore_ascii_case("src") {
                    return Some((val_start, val_end, Some(q)));
                }
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let val_end = i;
                if name.eq_ignore_ascii_case("src") {
                    return Some((val_start, val_end, None));
                }
            }
        }
    }
    None
}

fn html_escape_attr_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn parse_snapshot_value(val: &Value) -> DomSnapshot {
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
    let turn_id = val
        .get("turnId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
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
    let response_blocks_pending_media = val
        .get("responseBlocksPendingMedia")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|x| x.as_bool().unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    let has_pending_media = val
        .get("hasPendingMedia")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let reply_images = val
        .get("replyImages")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let src = obj.get("src")?.as_str()?.trim().to_string();
                    if src.is_empty() {
                        return None;
                    }
                    Some(ReplyImageDescriptor {
                        src,
                        alt: obj
                            .get("alt")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        is_generated: obj
                            .get("isGenerated")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        complete: obj
                            .get("complete")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        natural_width: obj
                            .get("naturalWidth")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32,
                        natural_height: obj
                            .get("naturalHeight")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let active_confirmation_card = val
        .get("activeConfirmationCard")
        .and_then(parse_confirmation_card_value);
    let turn_error = val
        .get("turnError")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    DomSnapshot {
        url,
        auth_blocked,
        is_generating,
        completion_confirmed,
        turn_id,
        thought_heading,
        thought_items,
        thought_complete,
        response_html,
        response_blocks_html,
        response_blocks_pending_media,
        has_pending_media,
        reply_images,
        active_confirmation_card,
        turn_error,
    }
}

pub fn parse_confirmation_card_value(val: &Value) -> Option<ConfirmationCard> {
    let obj = val.as_object()?;
    let title = obj.get("title").and_then(|v| v.as_str())?.trim();
    let confirm_label = obj.get("confirmLabel").and_then(|v| v.as_str())?.trim();
    let cancel_label = obj.get("cancelLabel").and_then(|v| v.as_str())?.trim();
    if confirm_label.is_empty() || cancel_label.is_empty() {
        return None;
    }
    let summary_html = obj
        .get("summaryHtml")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let summary_text = obj
        .get("summaryText")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let summary = if !summary_html.trim().is_empty() {
        let md = crate::markdown::html_to_markdown(summary_html);
        if md.trim().is_empty() {
            summary_text.trim().to_string()
        } else {
            md.trim().to_string()
        }
    } else {
        summary_text.trim().to_string()
    };
    let allow_always_label = obj
        .get("allowAlwaysLabel")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let confirm_test_id = obj
        .get("confirmTestId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let cancel_test_id = obj
        .get("cancelTestId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let allow_always_test_id = obj
        .get("allowAlwaysTestId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let card_index = obj
        .get("cardIndex")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    Some(
        ConfirmationCard::new(
            if title.is_empty() {
                "Gemini Web Confirmation"
            } else {
                title
            },
            summary,
            confirm_label,
            cancel_label,
            confirm_test_id,
            cancel_test_id,
        )
        .with_allow_always(allow_always_label, allow_always_test_id)
        .with_card_index(card_index),
    )
}

pub fn build_click_confirmation_button_expr(
    selectors: &SelectorsConfig,
    card: &ConfirmationCard,
    action: ConfirmationButtonAction,
) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    let (action_str, target_test_id, target_label) = match action {
        ConfirmationButtonAction::Confirm => (
            "confirm",
            card.confirm_test_id.as_deref(),
            card.confirm_label.as_str(),
        ),
        ConfirmationButtonAction::AllowAlways => (
            "allow_always",
            card.allow_always_test_id.as_deref(),
            card.allow_always_label.as_deref().unwrap_or(""),
        ),
        ConfirmationButtonAction::Cancel => (
            "cancel",
            card.cancel_test_id.as_deref(),
            card.cancel_label.as_str(),
        ),
    };
    let target_test_id_json =
        serde_json::to_string(&target_test_id).map_err(|e| e.to_string())?;
    let target_label_json = serde_json::to_string(target_label).map_err(|e| e.to_string())?;
    let action_json = serde_json::to_string(action_str).map_err(|e| e.to_string())?;

    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const targetTestId = {target_test_id};
                const targetLabel = ({target_label} || '').replace(/\s+/g, ' ').trim().toLowerCase();
                const wantAction = {want_action};

                const isVisible = (el) => {{
                    if (!el) return false;
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0;
                }};
                const isEnabledVisible = (btn) => {{
                    if (!btn || !isVisible(btn)) return false;
                    if (btn.disabled) return false;
                    if (btn.getAttribute('disabled') !== null) return false;
                    if ((btn.getAttribute('aria-disabled') || '').toLowerCase() === 'true') return false;
                    const dataDis = btn.getAttribute('data-disabled');
                    if (dataDis !== null && dataDis.toLowerCase() !== 'false') return false;
                    return true;
                }};
                const cleanText = (el) => {{
                    if (!el) return '';
                    const clone = el.cloneNode(true);
                    clone.querySelectorAll("[aria-hidden='true'], mat-icon, svg").forEach(n => n.remove());
                    return (clone.innerText || clone.textContent || '').replace(/\s+/g, ' ').trim();
                }};
                const mergeRequiredFirst = (configured, required) => {{
                    const out = [];
                    for (const s of configured || []) {{
                        if (s && !out.includes(s)) out.push(s);
                    }}
                    for (let i = (required || []).length - 1; i >= 0; i--) {{
                        const req = required[i];
                        if (req && !out.includes(req)) out.unshift(req);
                    }}
                    return out;
                }};
                const thinkingContainerSelectors = mergeRequiredFirst(
                    cfg.thinking_container,
                    [
                        "[data-testid='spark-thinking-steps']",
                        "[data-test-id='spark-thinking-steps']",
                        "spark-thinking-steps",
                        ".spark-thinking-container"
                    ]
                );
                const confirmationCardContainers = mergeRequiredFirst(
                    cfg.confirmation_card_containers,
                    [
                        "section[data-test-id='confirmation-action-card']",
                        "section[data-testid='confirmation-action-card']",
                        "[data-test-id='confirmation-action-card']",
                        "[data-testid='confirmation-action-card']",
                        "[data-test-id='gem-banner-description-slot']",
                        "[data-testid='gem-banner-description-slot']",
                        ".v2-body-content:has(.button-row)",
                        ".v2-body-content:has(.button-group)"
                    ]
                );
                const isExcluded = (el) => {{
                    if (!el) return true;
                    for (const s of cfg.confirmation_exclude_containers || []) {{
                        try {{ if (el.closest(s)) return true; }} catch (_) {{}}
                    }}
                    for (const s of thinkingContainerSelectors) {{
                        try {{ if (el.closest(s)) return true; }} catch (_) {{}}
                    }}
                    return false;
                }};
                const matchesLabel = (text, labels) => {{
                    const cleaned = (text || '').replace(/\s+/g, ' ').trim();
                    if (!cleaned || cleaned.length > 32) return false;
                    const lower = cleaned.toLowerCase();
                    for (const raw of labels || []) {{
                        const label = (raw || '').replace(/\s+/g, ' ').trim().toLowerCase();
                        if (!label) continue;
                        if (lower === label) return true;
                        if (/^[\x00-\x7f]+$/.test(label)) {{
                            if (lower.startsWith(label)) {{
                                const ch = lower.charAt(label.length);
                                if (ch === ' ' || ch === '(' || ch === '-') return true;
                            }}
                        }} else if (lower.startsWith(label) && cleaned.length <= 12) {{
                            return true;
                        }}
                    }}
                    return false;
                }};
                const matchesButtonSelectors = (btn, list) => (list || []).some(sel => {{
                    try {{ return btn.matches(sel); }} catch (_) {{ return false; }}
                }});

                let latestTurn = null;
                for (const s of cfg.turn_containers || []) {{
                    try {{
                        const els = document.querySelectorAll(s);
                        if (els.length > 0) {{
                            latestTurn = els[els.length - 1];
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                if (!latestTurn) return false;

                const clickBtn = (btn) => {{
                    try {{ btn.scrollIntoView({{ block: 'nearest' }}); }} catch (_) {{}}
                    btn.click();
                    return true;
                }};

                // Pass 1: Explicit confirmation card containers (newest first)
                for (const s of confirmationCardContainers) {{
                    try {{
                        const cards = Array.from(latestTurn.querySelectorAll(s)).reverse();
                        for (const cardEl of cards) {{
                            if (isExcluded(cardEl) || !isVisible(cardEl)) continue;
                            const btns = Array.from(cardEl.querySelectorAll('button')).filter(isEnabledVisible);
                            let confirmBtn = null;
                            let allowAlwaysBtn = null;
                            let cancelBtn = null;
                            let exactTestIdBtn = null;
                            for (const b of btns) {{
                                const txt = cleanText(b);
                                const tid = b.getAttribute('data-test-id') || b.getAttribute('data-testid') || '';
                                if (targetTestId && tid === targetTestId) {{
                                    exactTestIdBtn = b;
                                }}
                                const isX = matchesLabel(txt, cfg.confirmation_cancel_labels);
                                const isAA = !isX && (
                                    matchesLabel(txt, cfg.confirmation_allow_always_labels)
                                    || matchesButtonSelectors(b, cfg.confirmation_allow_always_buttons)
                                );
                                const isC = !isX && !isAA && matchesLabel(txt, cfg.confirmation_confirm_labels);
                                if (isX) {{
                                    if (!cancelBtn) cancelBtn = b;
                                }} else if (isAA) {{
                                    if (!allowAlwaysBtn) allowAlwaysBtn = b;
                                }} else if (isC) {{
                                    if (!confirmBtn) confirmBtn = b;
                                }} else if (matchesButtonSelectors(b, cfg.confirmation_confirm_buttons)) {{
                                    if (!confirmBtn) confirmBtn = b;
                                }} else if (matchesButtonSelectors(b, cfg.confirmation_cancel_buttons)) {{
                                    if (!cancelBtn) cancelBtn = b;
                                }}
                            }}
                            if (confirmBtn && cancelBtn && confirmBtn !== cancelBtn) {{
                                if (exactTestIdBtn) {{
                                    return clickBtn(exactTestIdBtn);
                                }}
                                if (wantAction === 'allow_always') {{
                                    if (allowAlwaysBtn) return clickBtn(allowAlwaysBtn);
                                    if (targetLabel) {{
                                        const byLbl = btns.find(b => b !== cancelBtn && cleanText(b).toLowerCase() === targetLabel);
                                        if (byLbl) return clickBtn(byLbl);
                                    }}
                                    return false;
                                }}
                                return clickBtn(wantAction === 'confirm' ? confirmBtn : cancelBtn);
                            }}
                        }}
                    }} catch (_) {{}}
                }}

                // Pass 2: Generic container fallback requiring BOTH active confirm & cancel buttons
                const allBtns = Array.from(latestTurn.querySelectorAll('button')).filter(b => !isExcluded(b) && isEnabledVisible(b));
                const cancels = allBtns.filter(b => matchesLabel(cleanText(b), cfg.confirmation_cancel_labels));
                const cancelSet = new Set(cancels);
                const allowAlwaysList = allBtns.filter(b => !cancelSet.has(b) && matchesLabel(cleanText(b), cfg.confirmation_allow_always_labels));
                const allowAlwaysSet = new Set(allowAlwaysList);
                const confirms = allBtns.filter(b => !cancelSet.has(b) && !allowAlwaysSet.has(b) && matchesLabel(cleanText(b), cfg.confirmation_confirm_labels));
                let fallbackBtn = null;
                for (let ci = confirms.length - 1; ci >= 0; ci--) {{
                    const cb = confirms[ci];
                    for (let xi = cancels.length - 1; xi >= 0; xi--) {{
                        const xb = cancels[xi];
                        if (cb === xb) continue;
                        let p = cb.parentElement;
                        let foundLca = null;
                        for (let depth = 0; depth < 6 && p && p !== latestTurn; depth++) {{
                            if (p.contains(xb)) {{ foundLca = p; break; }}
                            p = p.parentElement;
                        }}
                        if (foundLca) {{
                            let chosen = null;
                            if (wantAction === 'allow_always') {{
                                chosen = allowAlwaysList.find(b => b !== cb && b !== xb && foundLca.contains(b)) || null;
                            }} else if (wantAction === 'confirm') {{
                                chosen = cb;
                            }} else {{
                                chosen = xb;
                            }}
                            if (!chosen) continue;
                            if (!targetLabel || cleanText(chosen).toLowerCase() === targetLabel) {{
                                return clickBtn(chosen);
                            }}
                            if (!fallbackBtn) {{
                                fallbackBtn = chosen;
                            }}
                        }}
                    }}
                }}
                if (fallbackBtn) {{
                    return clickBtn(fallbackBtn);
                }}
                return false;
            }})()"#,
        cfg = selectors_json,
        target_test_id = target_test_id_json,
        target_label = target_label_json,
        want_action = action_json,
    ))
}

impl GeminiWebManager {
    /// Close any idle managed tabs associated with `session_id` or `chat_id` (never closing busy tabs
    /// and never closing the last remaining Chrome page tab).
    pub async fn close_managed_tabs_for_session(
        &self,
        session_id: &str,
        chat_id: Option<&str>,
    ) -> Result<usize, GeminiError> {
        let cur_url = self.current_cdp_url().await;
        let cdp = CdpClient::new(cur_url);
        if cdp.version().await.is_err() {
            return Ok(0);
        }
        let targets = cdp.list_targets().await.map_err(GeminiError::Transport)?;
        let live_pages: Vec<_> = targets.iter().filter(|t| t.target_type == "page").collect();
        let mut remaining_pages = live_pages.len();
        let live_ids: HashSet<String> = live_pages.iter().map(|t| t.id.clone()).collect();

        let managed = self.tab_store.list();
        let mut to_close: Vec<String> = Vec::new();
        for tab in &managed {
            if !live_ids.contains(&tab.target_id) || tab.busy {
                continue;
            }
            let matches_session = tab.session_id == session_id;
            let matches_chat = chat_id
                .map(|cid| extract_gemini_chat_id(&tab.url).as_deref() == Some(cid))
                .unwrap_or(false);
            if (matches_session || matches_chat) && remaining_pages > 1 {
                to_close.push(tab.target_id.clone());
                remaining_pages -= 1;
            }
        }

        for tid in &to_close {
            let _ = cdp.close_tab(tid).await;
        }
        let _ = self.tab_store.remove_targets(&to_close);
        {
            let mut map = self.session_tabs.lock().await;
            map.remove(session_id);
        }
        Ok(to_close.len())
    }

    /// Delete a specific Gemini Web conversation (`/app/<chat_id>`) using the 3-step sidebar flow:
    /// 1. Locate exact `/app/<chat_id>` row (never by title alone) & click its row-scoped `actions-menu-button`.
    /// 2. Open menu panel & click Delete via multi-signal matching (test ID -> Material icon -> multi-language text).
    /// 3. Confirm `Delete chat?` dialog (excluding Cancel) & verify `<chat_id>` disappears from sidebar.
    ///
    /// Never auto-launches Chrome and never touches busy tabs or unrelated user chats.
    pub async fn delete_conversation(
        &self,
        session_id: &str,
        conversation_url: &str,
    ) -> Result<DeleteConversationOutcome, GeminiError> {
        let Some(chat_id) = extract_gemini_chat_id(conversation_url) else {
            return Err(GeminiError::Internal(format!(
                "Refusing to delete invalid Gemini Web conversation URL '{}'",
                conversation_url
            )));
        };

        let cur_url = self.current_cdp_url().await;
        let cdp = CdpClient::new(cur_url.clone());
        if let Err(e) = cdp.version().await {
            return Err(GeminiError::Transport(format!(
                "Chrome CDP unreachable at {} while deleting chat '{}': {}",
                cur_url, chat_id, e
            )));
        }

        let setup_lock_path = self.data_dir.join("cdp-setup.lock");
        let _setup_lock = tokio::task::spawn_blocking(move || {
            FileLock::acquire(setup_lock_path, Duration::from_secs(30))
        })
        .await
        .map_err(|e| GeminiError::Internal(format!("Setup lock join error: {}", e)))?
        .map_err(GeminiError::Transport)?;

        let targets = cdp.list_targets().await.map_err(GeminiError::Transport)?;
        let managed = self.tab_store.list();
        let busy_targets: HashSet<String> = managed
            .iter()
            .filter(|t| t.busy)
            .map(|t| t.target_id.clone())
            .collect();

        if managed.iter().any(|t| {
            t.busy
                && (t.session_id == session_id
                    || extract_gemini_chat_id(&t.url).as_deref() == Some(chat_id.as_str()))
        }) {
            return Err(GeminiError::Internal(format!(
                "Refusing to delete chat '{}': session '{}' has a busy tab",
                chat_id, session_id
            )));
        }

        let gemini_pages: Vec<_> = targets
            .iter()
            .filter(|t| {
                t.target_type == "page"
                    && t.url.contains("gemini.google.com/app")
                    && !busy_targets.contains(&t.id)
            })
            .collect();

        let preferred_tab = gemini_pages
            .iter()
            .find(|t| extract_gemini_chat_id(&t.url).as_deref() != Some(chat_id.as_str()))
            .or_else(|| gemini_pages.first())
            .map(|t| t.id.clone());

        let (work_tid, created_temp_tab) = match preferred_tab {
            Some(tid) => (tid, false),
            None => {
                let target = cdp
                    .create_background_tab(GEMINI_APP_URL)
                    .await
                    .map_err(GeminiError::Transport)?;
                (target.id, true)
            }
        };

        let result = self
            .delete_conversation_on_tab(&cdp, &work_tid, &chat_id, created_temp_tab)
            .await;

        if created_temp_tab {
            if let Ok(after_targets) = cdp.list_targets().await {
                let page_count = after_targets
                    .iter()
                    .filter(|t| t.target_type == "page")
                    .count();
                if page_count > 1 {
                    let _ = cdp.close_tab_verified(&work_tid).await;
                }
            }
        }

        let outcome = result?;
        let _ = self
            .close_managed_tabs_for_session(session_id, Some(&chat_id))
            .await;
        Ok(outcome)
    }

    async fn delete_conversation_on_tab(
        &self,
        cdp: &CdpClient,
        target_id: &str,
        chat_id: &str,
        is_fresh_tab: bool,
    ) -> Result<DeleteConversationOutcome, GeminiError> {
        let mut conn = cdp
            .connect_to_target(target_id)
            .await
            .map_err(GeminiError::Transport)?;

        if is_fresh_tab {
            let (_tx, mut cancel_rx) = watch::channel(false);
            self.wait_for_ready_or_auth(&mut conn, &mut cancel_rx, true)
                .await?;
        }

        let selectors_json = serde_json::to_string(&self.selectors)
            .map_err(|e| GeminiError::Internal(e.to_string()))?;

        let ensure_sidebar_expr = build_ensure_sidebar_expr(&self.selectors)
            .map_err(GeminiError::Internal)?;

        let mut sidebar_ready = false;
        let mut clicked_open = false;
        for _ in 0..15 {
            let res = conn
                .evaluate_json(&ensure_sidebar_expr)
                .await
                .map_err(GeminiError::Transport)?;
            if res
                .get("expanded")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                sidebar_ready = true;
                break;
            }
            if res
                .get("clicked")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                clicked_open = true;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !sidebar_ready {
            return Err(GeminiError::Internal(format!(
                "Sidebar conversation list did not become visible (clicked_open={})",
                clicked_open
            )));
        }

        let step1_find_and_open_menu_expr =
            build_step1_find_and_open_menu_expr(&self.selectors, chat_id)
                .map_err(GeminiError::Internal)?;

        let mut menu_clicked = false;
        let mut stale_scrolls = 0u32;
        let mut last_total_links = 0u64;
        for _ in 0..14 {
            let res = conn
                .evaluate_json(&step1_find_and_open_menu_expr)
                .await
                .map_err(GeminiError::Transport)?;
            let status = res
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            last_total_links = res
                .get("totalLinks")
                .and_then(|v| v.as_u64())
                .unwrap_or(last_total_links);
            match status {
                "menu_clicked" => {
                    menu_clicked = true;
                    break;
                }
                "row_scope_ambiguous" => {
                    return Err(GeminiError::Internal(format!(
                        "Refusing to delete '{}': could not isolate single conversation row in sidebar",
                        chat_id
                    )));
                }
                "no_menu_button" => {
                    return Err(GeminiError::Internal(format!(
                        "Conversation '{}' row has no actions menu button (may be busy/streaming)",
                        chat_id
                    )));
                }
                "not_found" => {
                    let scrolled = res
                        .get("scrolled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !scrolled {
                        stale_scrolls += 1;
                        if stale_scrolls >= 2 {
                            break;
                        }
                    } else {
                        stale_scrolls = 0;
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                other => {
                    return Err(GeminiError::Internal(format!(
                        "Unexpected sidebar step 1 status '{}' for '{}'",
                        other, chat_id
                    )));
                }
            }
        }

        if !menu_clicked {
            if last_total_links > 0 {
                return Ok(DeleteConversationOutcome::NotFoundInSidebar);
            }
            return Err(GeminiError::Internal(format!(
                "Could not locate '{}' and sidebar contained 0 links",
                chat_id
            )));
        }

        let step2_click_delete_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
                }};
                let panels = [];
                for (const sel of cfg.sidebar_menu_panels || []) {{
                    try {{
                        for (const p of document.querySelectorAll(sel)) {{
                            if (isVis(p) && !panels.includes(p)) panels.push(p);
                        }}
                    }} catch (_) {{}}
                }}
                if (panels.length === 0) {{
                    return {{ status: 'waiting_menu' }};
                }}
                const panel = panels[panels.length - 1];

                for (const sel of cfg.sidebar_delete_menu_items || []) {{
                    try {{
                        const el = panel.querySelector(sel);
                        if (el && isVis(el)) {{
                            el.click();
                            return {{ status: 'clicked', signal: 'test_id', text: (el.innerText || '').trim() }};
                        }}
                    }} catch (_) {{}}
                }}

                const items = Array.from(panel.querySelectorAll('[role="menuitem"], button, a')).filter(isVis);
                const iconNames = (cfg.sidebar_delete_icon_names || []).map(s => s.trim().toLowerCase());
                const deleteLabels = (cfg.sidebar_delete_labels || []).map(s => s.trim().toLowerCase());

                for (const item of items) {{
                    const icons = Array.from(item.querySelectorAll('mat-icon, .material-symbols-outlined, .google-symbols, span'));
                    for (const ic of icons) {{
                        const name = (
                            ic.getAttribute('fonticon') ||
                            ic.getAttribute('data-mat-icon-name') ||
                            ic.textContent || ''
                        ).trim().toLowerCase();
                        if (iconNames.includes(name)) {{
                            item.click();
                            return {{ status: 'clicked', signal: 'icon', icon: name, text: (item.innerText || '').trim() }};
                        }}
                    }}
                }}

                for (const item of items) {{
                    const aria = (item.getAttribute('aria-label') || '').trim().toLowerCase();
                    const lines = (item.innerText || item.textContent || '')
                        .split(/\r?\n/)
                        .map(s => s.trim().toLowerCase())
                        .filter(Boolean);
                    const matched = deleteLabels.some(lbl =>
                        lbl && (aria === lbl || aria.startsWith(lbl + ' ') || lines.some(ln => ln === lbl || ln.startsWith(lbl + ' ')))
                    );
                    if (matched) {{
                        item.click();
                        return {{ status: 'clicked', signal: 'label', text: (item.innerText || '').trim() }};
                    }}
                }}

                return {{
                    status: 'delete_item_not_found',
                    items: items.map(i => ({{
                        dt: i.getAttribute('data-test-id') || i.getAttribute('data-testid'),
                        aria: i.getAttribute('aria-label'),
                        text: (i.innerText || '').trim().slice(0, 60)
                    }}))
                }};
            }})()"#,
            cfg = selectors_json
        );

        let mut delete_clicked = false;
        let mut last_step2 = Value::Null;
        for _ in 0..15 {
            let res = conn
                .evaluate_json(&step2_click_delete_expr)
                .await
                .map_err(GeminiError::Transport)?;
            let status = res
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            last_step2 = res;
            if status == "clicked" {
                delete_clicked = true;
                break;
            }
            if status == "delete_item_not_found" {
                let _ = conn
                    .evaluate_json("document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))")
                    .await;
                return Err(GeminiError::Internal(format!(
                    "Delete menu item not found for '{}': {}",
                    chat_id, last_step2
                )));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !delete_clicked {
            let _ = conn
                .evaluate_json("document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))")
                .await;
            return Err(GeminiError::Internal(format!(
                "Actions menu panel did not appear for '{}': {}",
                chat_id, last_step2
            )));
        }

        let step3_confirm_expr = format!(
            r#"(() => {{
                const cfg = {cfg};
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
                }};
                let dialogs = [];
                for (const sel of cfg.sidebar_confirm_dialogs || []) {{
                    try {{
                        for (const d of document.querySelectorAll(sel)) {{
                            if (isVis(d) && !dialogs.includes(d)) dialogs.push(d);
                        }}
                    }} catch (_) {{}}
                }}
                if (dialogs.length === 0) {{
                    return {{ status: 'waiting_dialog' }};
                }}
                const dialog = dialogs[dialogs.length - 1];
                const cancelLabels = (cfg.sidebar_delete_cancel_labels || []).map(s => s.trim().toLowerCase());
                const deleteLabels = (cfg.sidebar_delete_labels || []).map(s => s.trim().toLowerCase());
                const isCancel = (btn) => {{
                    const txt = ((btn.innerText || btn.textContent || '') + ' ' + (btn.getAttribute('aria-label') || '')).trim().toLowerCase();
                    return cancelLabels.some(c => c && (txt === c || txt.includes(c)));
                }};

                for (const sel of cfg.sidebar_delete_confirm_buttons || []) {{
                    try {{
                        const btn = dialog.querySelector(sel);
                        if (btn && isVis(btn) && !btn.disabled && !isCancel(btn)) {{
                            btn.click();
                            return {{ status: 'confirmed', signal: 'test_id', text: (btn.innerText || '').trim() }};
                        }}
                    }} catch (_) {{}}
                }}

                const buttons = Array.from(dialog.querySelectorAll('button')).filter(b => isVis(b) && !b.disabled);
                for (const btn of buttons) {{
                    if (isCancel(btn)) continue;
                    const txt = (btn.innerText || btn.textContent || '').trim().toLowerCase();
                    const aria = (btn.getAttribute('aria-label') || '').trim().toLowerCase();
                    const matched = deleteLabels.some(lbl =>
                        lbl && (txt === lbl || txt.startsWith(lbl + ' ') || aria === lbl || aria.startsWith(lbl + ' '))
                    );
                    if (matched) {{
                        btn.click();
                        return {{ status: 'confirmed', signal: 'label', text: (btn.innerText || '').trim() }};
                    }}
                }}

                return {{
                    status: 'confirm_button_not_found',
                    buttons: buttons.map(b => ({{
                        dt: b.getAttribute('data-test-id') || b.getAttribute('data-testid'),
                        aria: b.getAttribute('aria-label'),
                        text: (b.innerText || '').trim().slice(0, 60)
                    }}))
                }};
            }})()"#,
            cfg = selectors_json
        );

        let mut confirmed = false;
        let mut last_step3 = Value::Null;
        for _ in 0..15 {
            let res = conn
                .evaluate_json(&step3_confirm_expr)
                .await
                .map_err(GeminiError::Transport)?;
            let status = res
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            last_step3 = res;
            if status == "confirmed" {
                confirmed = true;
                break;
            }
            if status == "confirm_button_not_found" {
                let _ = conn
                    .evaluate_json("document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }))")
                    .await;
                return Err(GeminiError::Internal(format!(
                    "Delete confirm button not found for '{}': {}",
                    chat_id, last_step3
                )));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if !confirmed {
            return Err(GeminiError::Internal(format!(
                "Delete confirmation dialog did not appear for '{}': {}",
                chat_id, last_step3
            )));
        }

        let verify_gone_expr = build_verify_gone_expr(&self.selectors, chat_id)
            .map_err(GeminiError::Internal)?;

        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let res = conn
                .evaluate_json(&verify_gone_expr)
                .await
                .map_err(GeminiError::Transport)?;
            let dialog_open = res
                .get("dialogOpen")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let still_present = res
                .get("stillPresent")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !dialog_open && !still_present {
                return Ok(DeleteConversationOutcome::Deleted);
            }
        }

        Err(GeminiError::Internal(format!(
            "Timed out waiting for chat '{}' to disappear from Gemini Web sidebar after confirm",
            chat_id
        )))
    }
}

const SIDEBAR_LINKS_HELPER_JS: &str = r#"
                const getSidebarRoots = () => {
                    const roots = [];
                    const sels = (cfg.sidebar_containers && cfg.sidebar_containers.length > 0)
                        ? cfg.sidebar_containers
                        : (cfg.sidebar_scroll_containers || []);
                    for (const sel of sels) {
                        try {
                            const matched = Array.from(document.querySelectorAll(sel));
                            for (const el of matched) {
                                if (!roots.includes(el)) roots.push(el);
                            }
                            if (roots.length > 0) break;
                        } catch (_) {}
                    }
                    return roots;
                };
                const getSidebarLinks = () => {
                    const out = [];
                    const seen = new Set();
                    for (const root of getSidebarRoots()) {
                        for (const a of root.querySelectorAll('a[href*="/app/"]')) {
                            if (!seen.has(a)) {
                                seen.add(a);
                                out.push(a);
                            }
                        }
                    }
                    return out;
                };
"#;

pub fn build_ensure_sidebar_expr(selectors: &SelectorsConfig) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
                }};
                {helper}
                const links = getSidebarLinks().filter(isVis);
                if (links.length > 0) {{
                    return {{ expanded: true, visibleLinks: links.length, clicked: false }};
                }}
                for (const sel of cfg.sidebar_open_button || []) {{
                    try {{
                        const btn = document.querySelector(sel);
                        if (btn && isVis(btn)) {{
                            btn.click();
                            return {{ expanded: false, visibleLinks: 0, clicked: true }};
                        }}
                    }} catch (_) {{}}
                }}
                return {{ expanded: false, visibleLinks: 0, clicked: false }};
            }})()"#,
        cfg = selectors_json,
        helper = SIDEBAR_LINKS_HELPER_JS
    ))
}

pub fn build_step1_find_and_open_menu_expr(
    selectors: &SelectorsConfig,
    chat_id: &str,
) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    let chat_id_json = serde_json::to_string(chat_id).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const chatId = {cid};
                const esc = chatId.replace(/[.*+?^${{}}()|[\]\\]/g, '\\$&');
                const hrefRe = new RegExp('/app/' + esc + '(?:$|[/?#])');
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
                }};
                {helper}
                const allLinks = getSidebarLinks();
                const matchLink = allLinks.find(a => hrefRe.test(a.getAttribute('href') || ''));
                if (!matchLink) {{
                    let scrolled = false;
                    for (const sel of cfg.sidebar_scroll_containers || []) {{
                        try {{
                            const els = Array.from(document.querySelectorAll(sel));
                            for (const c of els) {{
                                if (c.scrollHeight > c.clientHeight + 20) {{
                                    const before = c.scrollTop;
                                    c.scrollTop = before + Math.max(400, Math.floor(c.clientHeight * 0.8));
                                    if (c.scrollTop > before) {{
                                        scrolled = true;
                                        break;
                                    }}
                                }}
                            }}
                            if (scrolled) break;
                        }} catch (_) {{}}
                    }}
                    return {{ status: 'not_found', totalLinks: allLinks.length, scrolled }};
                }}

                let row = null;
                for (const sel of cfg.sidebar_conversation_rows || []) {{
                    try {{
                        const cand = matchLink.closest(sel);
                        if (cand && cand.querySelectorAll('a[href*="/app/"]').length === 1) {{
                            row = cand;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                if (!row && matchLink.parentElement && matchLink.parentElement.querySelectorAll('a[href*="/app/"]').length === 1) {{
                    row = matchLink.parentElement;
                }}
                if (!row) {{
                    return {{ status: 'row_scope_ambiguous', totalLinks: allLinks.length }};
                }}

                row.scrollIntoView({{ block: 'center', behavior: 'instant' }});
                for (const evType of ['mouseenter', 'mouseover', 'mousemove']) {{
                    row.dispatchEvent(new MouseEvent(evType, {{ bubbles: true, cancelable: true }}));
                    matchLink.dispatchEvent(new MouseEvent(evType, {{ bubbles: true, cancelable: true }}));
                }}

                let menuBtn = null;
                for (const sel of cfg.sidebar_actions_menu_button || []) {{
                    try {{
                        const b = row.querySelector(sel);
                        if (b) {{
                            menuBtn = b;
                            break;
                        }}
                    }} catch (_) {{}}
                }}
                if (!menuBtn) {{
                    return {{ status: 'no_menu_button', totalLinks: allLinks.length }};
                }}
                menuBtn.click();
                return {{
                    status: 'menu_clicked',
                    ariaLabel: menuBtn.getAttribute('aria-label') || '',
                    totalLinks: allLinks.length,
                    visible: isVis(menuBtn)
                }};
            }})()"#,
        cfg = selectors_json,
        cid = chat_id_json,
        helper = SIDEBAR_LINKS_HELPER_JS
    ))
}

pub fn build_verify_gone_expr(
    selectors: &SelectorsConfig,
    chat_id: &str,
) -> Result<String, String> {
    let selectors_json = serde_json::to_string(selectors).map_err(|e| e.to_string())?;
    let chat_id_json = serde_json::to_string(chat_id).map_err(|e| e.to_string())?;
    Ok(format!(
        r#"(() => {{
                const cfg = {cfg};
                const chatId = {cid};
                const esc = chatId.replace(/[.*+?^${{}}()|[\]\\]/g, '\\$&');
                const hrefRe = new RegExp('/app/' + esc + '(?:$|[/?#])');
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    const cs = window.getComputedStyle(el);
                    return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none';
                }};
                {helper}
                const dialogOpen = (cfg.sidebar_confirm_dialogs || []).some(sel => {{
                    try {{ return Array.from(document.querySelectorAll(sel)).some(isVis); }} catch (_) {{ return false; }}
                }});
                const stillPresent = getSidebarLinks()
                    .some(a => hrefRe.test(a.getAttribute('href') || ''));
                return {{ dialogOpen, stillPresent }};
            }})()"#,
        cfg = selectors_json,
        cid = chat_id_json,
        helper = SIDEBAR_LINKS_HELPER_JS
    ))
}

pub fn is_valid_gemini_chat_id(seg: &str) -> bool {
    !seg.is_empty()
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn extract_gemini_chat_id(url: &str) -> Option<String> {
    if !url.contains("gemini.google.com") {
        return None;
    }
    if let Some(idx) = url.find("/app/") {
        let rest = &url[idx + 5..];
        let seg = rest.split(['?', '#', '/']).next().unwrap_or("").trim();
        if is_valid_gemini_chat_id(seg) {
            return Some(seg.to_string());
        }
    }
    if let Some(idx) = url.find("/gem/") {
        let rest = &url[idx + 5..];
        let mut parts = rest.split(['?', '#']).next().unwrap_or("").split('/');
        let gem_id = parts.next().unwrap_or("").trim();
        let chat_id = parts.next().unwrap_or("").trim();
        if !gem_id.is_empty() && is_valid_gemini_chat_id(chat_id) {
            return Some(chat_id.to_string());
        }
    }
    None
}

pub fn is_conversation_url(url: &str) -> bool {
    extract_gemini_chat_id(url).is_some()
}

/// Return true if `url` is a bare Gemini home / new-chat tab (e.g.
/// `https://gemini.google.com/app` or `https://gemini.google.com/u/0/app`,
/// with optional trailing slash/query/hash) and NOT a specific conversation
/// (`/app/<chat_id>`, `/gem/<gem>/<chat_id>`) or `/usage`.
pub fn is_bare_gemini_app_url(url: &str) -> bool {
    let trimmed = url.trim();
    if !trimmed.contains("gemini.google.com") || extract_gemini_chat_id(trimmed).is_some() {
        return false;
    }
    let without_query = trimmed.split(['?', '#']).next().unwrap_or("");
    let path_only = without_query.trim_end_matches('/');
    if let Some(before_app) = path_only.strip_suffix("/app") {
        if before_app.ends_with("gemini.google.com") {
            return true;
        }
        if let Some(u_idx) = before_app.rfind("/u/") {
            let host_part = &before_app[..u_idx];
            let acct_part = &before_app[u_idx + 3..];
            if host_part.ends_with("gemini.google.com")
                && !acct_part.is_empty()
                && acct_part.chars().all(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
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

pub fn build_chrome_launch_args(port: u16, profile_dir: &Path, start_url: &str) -> Vec<String> {
    vec![
        format!("--remote-debugging-port={}", port),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-features=CalculateNativeWinOcclusion".to_string(),
        start_url.to_string(),
    ]
}

fn spawn_dedicated_chrome(args: &LaunchChromeArgs) -> Result<(PathBuf, PathBuf, u16), String> {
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

    let launch_args = build_chrome_launch_args(port, &profile_dir, &args.url);
    StdCommand::new(&chrome_exe)
        .args(&launch_args)
        .spawn()
        .map_err(|e| format!("Failed to spawn Chrome: {}", e))?;

    Ok((chrome_exe, profile_dir, port))
}

pub async fn run_launch_chrome(args: &LaunchChromeArgs) -> Result<(), String> {
    let (chrome_exe, profile_dir, port) = spawn_dedicated_chrome(args)?;

    println!("Launching Chrome: {}", chrome_exe.display());
    println!("  Profile dir : {}", profile_dir.display());
    println!("  CDP URL     : {}", args.cdp_url);
    println!("  Start URL   : {}", args.url);
    if args.background {
        println!("  Mode        : background (off-taskbar once CDP is ready)");
    }

    let cdp = CdpClient::new(args.cdp_url.clone());
    let mut cdp_ready = false;
    let poll_attempts = if args.background { 30 } else { 10 };
    for _ in 0..poll_attempts {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if cdp.version().await.is_ok() {
            cdp_ready = true;
            break;
        }
    }

    // Persist config.json only after Chrome spawned cleanly (and CDP confirmed when available)
    let persisted_path = save_persisted_cdp_url(&args.data_dir, &args.cdp_url)?;
    println!("  Config      : {}", persisted_path.display());

    if args.background {
        if cdp_ready {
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
    println!(
        "Default session mode: {}",
        args.default_session_mode.as_str()
    );
    println!(
        "Timeouts : {}s total / {}s idle{}",
        args.turn_timeout_secs,
        args.turn_idle_timeout_secs,
        if args.turn_idle_timeout_secs == 0 {
            " (disabled)"
        } else {
            ""
        }
    );
    if let Some(cfg) = load_persisted_config(&args.data_dir) {
        let mut details = Vec::new();
        if let Some(saved) = cfg.cdp_url {
            details.push(format!("cdp_url={}", saved));
        }
        if let Some(m) = cfg.default_model {
            details.push(format!("default_model={}", m.as_str()));
        }
        if let Some(sm) = cfg.default_session_mode {
            details.push(format!("default_session_mode={}", sm.as_str()));
        }
        if let Some(t) = cfg.turn_timeout_secs {
            details.push(format!("turn_timeout_secs={}", t));
        }
        if let Some(idle) = cfg.turn_idle_timeout_secs {
            details.push(format!("turn_idle_timeout_secs={}", idle));
        }
        if let Some(tabs) = cfg.max_open_tabs {
            details.push(format!("max_open_tabs={}", tabs));
        }
        if !details.is_empty() {
            println!(
                "Config   : {} ({})",
                args.data_dir.join("config.json").display(),
                details.join(", ")
            );
        }
    }

    let loaded = SelectorsConfig::load(args.selectors_path.as_deref(), &args.data_dir)?;
    println!("Selectors: {}", loaded.source);
    let cwd = std::env::current_dir().ok();
    let (workspace_line, skills_line, workspace_err) = inspect_doctor_workspace_and_skills(
        args,
        cwd.as_deref(),
        crate::skills_index::default_global_skills_dir().as_deref(),
    );
    println!("{}", workspace_line);
    println!("{}", skills_line);
    if let Some(err) = workspace_err {
        return Err(err);
    }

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

pub fn inspect_doctor_workspace_and_skills(
    args: &DoctorArgs,
    cwd: Option<&Path>,
    global_skills_dir: Option<&Path>,
) -> (String, String, Option<String>) {
    let cwd_str = cwd.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let auto_bot = crate::workspace_context::is_orca_bot_workspace(&cwd_str);
    let mut resolved_bot_mode = auto_bot;

    let (workspace_line, workspace_err) = if !args.workspace_context_enabled {
        (
            "Workspace: disabled (--no-workspace-context)".to_string(),
            None,
        )
    } else {
        match crate::workspace_context::WorkspaceContextsConfig::load_with_env_defaults(
            args.workspace_context_enabled,
            args.workspace_contexts_path.as_deref(),
            &args.data_dir,
            args.env_bridge_node.as_deref(),
            args.env_per_turn_prefix.as_deref(),
        ) {
            Ok(Some((wc, src))) => {
                if let Some(resolved) = wc.resolve_for_cwd(&cwd_str) {
                    resolved_bot_mode = resolved.bot_mode;
                }
                let target_summary = if wc.targets.is_empty() {
                    "targets=0".to_string()
                } else {
                    let aliases: Vec<&str> = wc.targets.iter().map(|t| t.alias.as_str()).collect();
                    format!("targets={} [{}]", wc.targets.len(), aliases.join(", "))
                };
                let bot_tag = if resolved_bot_mode { ", bot_mode=true" } else { "" };
                (
                    format!(
                        "Workspace: {} (default={}, rules={}, {}{})",
                        src,
                        wc.default.is_some(),
                        wc.rules.len(),
                        target_summary,
                        bot_tag
                    ),
                    None,
                )
            }
            Ok(None) => {
                let bot_tag = if auto_bot { " [bot_mode=auto]" } else { "" };
                (format!("Workspace: none (optional){}", bot_tag), None)
            }
            Err(e) => (format!("Workspace: INVALID ({})", e), Some(e)),
        }
    };

    let bot_skills_dir = if resolved_bot_mode {
        cwd.map(|p| p.join("skills"))
    } else {
        None
    };
    let project_skills_dir = cwd.map(|p| p.join(".agents").join("skills"));
    let skills = crate::skills_index::discover_skills_in_roots_with_bot(
        bot_skills_dir.as_deref(),
        project_skills_dir.as_deref(),
        global_skills_dir,
        crate::skills_index::DEFAULT_MAX_SKILLS,
    );
    let skills_line = if skills.is_empty() {
        "Skills   : 0 discovered (.agents/skills)".to_string()
    } else {
        let names: Vec<String> = skills
            .entries
            .iter()
            .map(|e| format!("{}[{}]", e.name, e.scope.as_str()))
            .collect();
        let suffix = if skills.omitted_count > 0 {
            format!(" (+{} more)", skills.omitted_count)
        } else {
            String::new()
        };
        format!(
            "Skills   : {} discovered ({}){}",
            skills.entries.len() + skills.omitted_count,
            names.join(", "),
            suffix
        )
    };

    (workspace_line, skills_line, workspace_err)
}
