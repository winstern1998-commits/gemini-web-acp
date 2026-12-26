use crate::cdp::CdpClient;
use crate::cli::{LaunchChromeArgs, SyncDeletesArgs, WatchDeletesArgs};
use crate::config::GEMINI_APP_URL;
use crate::delete_audit::{DeleteTrigger, DEFAULT_HISTORY_LIMIT};
use crate::gemini_web::{is_bare_gemini_app_url, run_launch_chrome};
use crate::lock::FileLock;
use crate::sync_deletes::{
    execute_sync_deletes_with_trigger_and_lock_timeout, resolve_orca_db_path, SyncDeletesReport,
};
use crate::tab_pool::{now_millis, plan_idle_tab_sweep, ManagedTabStore};
use crate::window_ctrl::is_dedicated_chrome_visible;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex};

/// Single-instance OS lock filename held for the lifetime of `watch-deletes`.
pub const WATCH_DELETES_LOCK_FILE: &str = "watch-deletes.lock";
/// Default debounce window coalescing bursty SQLite WAL writes (3 seconds).
pub const DEFAULT_WATCH_DEBOUNCE_MS: u64 = 3000;
/// Default periodic fallback reconciliation interval (5 minutes; 0 disables).
pub const DEFAULT_WATCH_FALLBACK_INTERVAL_SECS: u64 = 300;
/// Default periodic idle-tab sweep interval inside `watch-deletes` (60 seconds; 0 disables).
pub const DEFAULT_IDLE_TAB_SWEEP_SECS: u64 = 60;

pub fn watch_deletes_lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(WATCH_DELETES_LOCK_FILE)
}

/// Non-blocking check reporting whether a `watch-deletes` daemon currently holds its OS lock.
pub fn is_watch_deletes_running(data_dir: &Path) -> bool {
    FileLock::is_locked(&watch_deletes_lock_path(data_dir))
}

/// Returns `true` if `changed_name` matches Orca's SQLite DB or one of its SQLite companion
/// files (`-wal`, `-journal`, `-shm`).
pub fn matches_watched_db_filename(changed_name: &str, db_file_name: &str) -> bool {
    let base = changed_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(changed_name)
        .trim();
    if base.is_empty() || db_file_name.is_empty() {
        return false;
    }

    #[cfg(windows)]
    let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    #[cfg(not(windows))]
    let eq = |a: &str, b: &str| a == b;

    if eq(base, db_file_name) {
        return true;
    }
    for suffix in ["-wal", "-journal", "-shm"] {
        let candidate = format!("{}{}", db_file_name, suffix);
        if eq(base, &candidate) {
            return true;
        }
    }
    false
}

/// Compute the follow-up wake-up delay for confirmed-missing sessions still inside grace (`s + 1`s).
pub fn compute_grace_followup_delay(next_grace_retry_secs: u64) -> Duration {
    Duration::from_secs(next_grace_retry_secs.saturating_add(1))
}

#[derive(Debug, Clone, Copy)]
pub struct WatchLoopConfig {
    pub debounce: Duration,
    pub fallback_interval: Option<Duration>,
    pub run_initial_pass: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleSweepSkipReason {
    Disabled,
    ChromeVisible,
    SetupLockBusy,
    CdpUnreachable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdleSweepReport {
    pub skipped: Option<IdleSweepSkipReason>,
    pub keepalive_created: bool,
    pub closed_target_ids: Vec<String>,
    pub failed_target_ids: Vec<String>,
}

/// Run a single fail-open idle-tab cleanup sweep against dedicated Chrome using current system time.
pub async fn run_idle_tab_sweep_once(
    cdp: &CdpClient,
    data_dir: &Path,
    idle_ttl_secs: u64,
    unmanaged_first_seen_ms: &mut HashMap<String, u64>,
) -> IdleSweepReport {
    run_idle_tab_sweep_at(
        cdp,
        data_dir,
        idle_ttl_secs,
        now_millis(),
        unmanaged_first_seen_ms,
    )
    .await
}

/// Deterministic timestamp-injected variant of [`run_idle_tab_sweep_once`] for unit & integration tests.
pub async fn run_idle_tab_sweep_at(
    cdp: &CdpClient,
    data_dir: &Path,
    idle_ttl_secs: u64,
    now_ms: u64,
    unmanaged_first_seen_ms: &mut HashMap<String, u64>,
) -> IdleSweepReport {
    if idle_ttl_secs == 0 {
        return IdleSweepReport {
            skipped: Some(IdleSweepSkipReason::Disabled),
            ..Default::default()
        };
    }

    // Guard 1: Pause completely while dedicated Chrome is visible to the user.
    // Also reset unmanaged first-seen timestamps so tabs viewed while visible get a full fresh TTL
    // after the user hides Chrome again.
    if is_dedicated_chrome_visible(cdp.base_url(), data_dir) {
        unmanaged_first_seen_ms.clear();
        return IdleSweepReport {
            skipped: Some(IdleSweepSkipReason::ChromeVisible),
            ..Default::default()
        };
    }

    // Coordinate with ensure_session_tab via non-blocking cdp-setup.lock so we never race with
    // active turn setup or block ACP prompt startup.
    let setup_lock_path = data_dir.join("cdp-setup.lock");
    let _setup_lock = match FileLock::try_acquire(&setup_lock_path) {
        Ok(Some(lock)) => lock,
        Ok(None) | Err(_) => {
            return IdleSweepReport {
                skipped: Some(IdleSweepSkipReason::SetupLockBusy),
                ..Default::default()
            };
        }
    };

    // Fail-open when Chrome CDP is offline/unreachable (zero log spam).
    let targets = match cdp.list_targets().await {
        Ok(t) => t,
        Err(_) => {
            return IdleSweepReport {
                skipped: Some(IdleSweepSkipReason::CdpUnreachable),
                ..Default::default()
            };
        }
    };

    let tab_store = ManagedTabStore::new(data_dir);
    let managed = tab_store.list();
    let plan = plan_idle_tab_sweep(
        &targets,
        &managed,
        unmanaged_first_seen_ms,
        now_ms,
        idle_ttl_secs,
    );

    if plan.tabs_to_close.is_empty() {
        return IdleSweepReport::default();
    }

    let mut remaining_page_count = targets.iter().filter(|t| t.target_type == "page").count();
    let mut keepalive_created = false;

    // Guard 3: Keep-alive invariant — before closing tabs such that 0 page tabs would remain,
    // FIRST open 1 bare https://gemini.google.com/app tab and verify it exists in /json/list!
    if plan.need_keepalive_bare_tab {
        let closing_set: HashSet<&str> = plan.tabs_to_close.iter().map(String::as_str).collect();
        if let Ok(new_target) = cdp.create_background_tab(GEMINI_APP_URL).await {
            let new_tid = new_target.id;
            if let Ok(refreshed) = cdp.list_targets().await {
                let keepalive_verified = refreshed.iter().any(|t| {
                    t.target_type == "page"
                        && (t.id == new_tid
                            || (is_bare_gemini_app_url(&t.url)
                                && !closing_set.contains(t.id.as_str())))
                });
                if keepalive_verified {
                    remaining_page_count = refreshed
                        .iter()
                        .filter(|t| t.target_type == "page")
                        .count();
                    keepalive_created = true;
                }
            }
        }
    }

    let mut closed_target_ids = Vec::new();
    let mut failed_target_ids = Vec::new();

    for tid in &plan.tabs_to_close {
        // Hard safety invariant: NEVER close the last remaining page tab in Chrome!
        if remaining_page_count <= 1 {
            break;
        }
        match cdp.close_tab_verified(tid).await {
            Ok(()) => {
                remaining_page_count = remaining_page_count.saturating_sub(1);
                unmanaged_first_seen_ms.remove(tid);
                closed_target_ids.push(tid.clone());
            }
            Err(_) => {
                failed_target_ids.push(tid.clone());
            }
        }
    }

    if !closed_target_ids.is_empty() {
        let _ = tab_store.remove_targets(&closed_target_ids);
        eprintln!(
            "[gemini-web-acp] watch-deletes: closed {} idle tab(s) (ttl={}s, keepalive_created={})",
            closed_target_ids.len(),
            idle_ttl_secs,
            keepalive_created
        );
    }

    IdleSweepReport {
        skipped: None,
        keepalive_created,
        closed_target_ids,
        failed_target_ids,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduledTimer {
    Debounce,
    GraceFollowup,
    Fallback,
    IdleTabSweep,
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() || *rx.borrow() {
            return;
        }
    }
}

/// Core debounced + grace-follow-up + fallback event loop for `watch-deletes`.
/// Testable with injected `fs_rx`, `shutdown_rx`, and `run_sync_pass`.
pub async fn run_watch_deletes_loop<F, Fut>(
    cfg: WatchLoopConfig,
    fs_rx: mpsc::UnboundedReceiver<()>,
    shutdown_rx: watch::Receiver<bool>,
    run_sync_pass: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<SyncDeletesReport, String>>,
{
    run_watch_deletes_loop_with_idle_sweep(
        cfg,
        None,
        fs_rx,
        shutdown_rx,
        run_sync_pass,
        || async {},
    )
    .await;
}

/// Extended `watch-deletes` event loop that also drives an independent periodic idle-tab sweep
/// timer without interfering with delete-sync debounce, grace follow-up, or fallback timers.
pub async fn run_watch_deletes_loop_with_idle_sweep<F, Fut, I, IFut>(
    cfg: WatchLoopConfig,
    idle_sweep_interval: Option<Duration>,
    mut fs_rx: mpsc::UnboundedReceiver<()>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut run_sync_pass: F,
    mut run_idle_sweep: I,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<SyncDeletesReport, String>>,
    I: FnMut() -> IFut,
    IFut: Future<Output = ()>,
{
    let mut debounce_deadline: Option<tokio::time::Instant> = None;
    let mut grace_followup_deadline: Option<tokio::time::Instant> = None;
    let mut fallback_deadline: Option<tokio::time::Instant> = cfg
        .fallback_interval
        .map(|d| tokio::time::Instant::now() + d);
    let mut idle_sweep_deadline: Option<tokio::time::Instant> =
        idle_sweep_interval.map(|d| tokio::time::Instant::now() + d);
    let mut last_error: Option<String> = None;
    let mut fs_channel_open = true;

    let apply_pass_outcome =
        |res: Result<SyncDeletesReport, String>,
         grace_dl: &mut Option<tokio::time::Instant>,
         fallback_dl: &mut Option<tokio::time::Instant>,
         last_err: &mut Option<String>| {
            let now = tokio::time::Instant::now();
            *fallback_dl = cfg.fallback_interval.map(|d| now + d);
            match res {
                Ok(report) => {
                    *last_err = None;
                    if !report.deleted.is_empty() || !report.failed.is_empty() {
                        eprintln!(
                            "[gemini-web-acp] watch-deletes: deleted={}, failed={}, confirmed={}",
                            report.deleted.len(),
                            report.failed.len(),
                            report.confirmed_present_marked
                        );
                    }
                    *grace_dl = report
                        .next_grace_retry_secs
                        .map(|rem| now + compute_grace_followup_delay(rem));
                }
                Err(err) => {
                    if last_err.as_deref() != Some(err.as_str()) {
                        eprintln!(
                            "[gemini-web-acp] watch-deletes: sync pass deferred (fail-open): {}",
                            err
                        );
                        *last_err = Some(err);
                    }
                    *grace_dl = None;
                }
            }
        };

    if cfg.run_initial_pass && !*shutdown_rx.borrow() {
        let res = run_sync_pass().await;
        apply_pass_outcome(
            res,
            &mut grace_followup_deadline,
            &mut fallback_deadline,
            &mut last_error,
        );
    }

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        // Pick the earliest active deadline among debounce, grace follow-up, fallback, and idle sweep.
        let mut next_timer: Option<(tokio::time::Instant, ScheduledTimer)> = None;
        for (dl_opt, kind) in [
            (debounce_deadline, ScheduledTimer::Debounce),
            (grace_followup_deadline, ScheduledTimer::GraceFollowup),
            (fallback_deadline, ScheduledTimer::Fallback),
            (idle_sweep_deadline, ScheduledTimer::IdleTabSweep),
        ] {
            if let Some(dl) = dl_opt {
                match next_timer {
                    Some((cur, _)) if dl >= cur => {}
                    _ => next_timer = Some((dl, kind)),
                }
            }
        }

        enum LoopEvent {
            Shutdown,
            FsChanged,
            FsClosed,
            TimerFired(ScheduledTimer),
        }

        let event = match (fs_channel_open, next_timer) {
            (true, Some((deadline, kind))) => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => LoopEvent::Shutdown,
                    msg = fs_rx.recv() => match msg {
                        Some(()) => LoopEvent::FsChanged,
                        None => LoopEvent::FsClosed,
                    },
                    _ = tokio::time::sleep_until(deadline) => LoopEvent::TimerFired(kind),
                }
            }
            (true, None) => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => LoopEvent::Shutdown,
                    msg = fs_rx.recv() => match msg {
                        Some(()) => LoopEvent::FsChanged,
                        None => LoopEvent::FsClosed,
                    },
                }
            }
            (false, Some((deadline, kind))) => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => LoopEvent::Shutdown,
                    _ = tokio::time::sleep_until(deadline) => LoopEvent::TimerFired(kind),
                }
            }
            (false, None) => {
                wait_for_shutdown(&mut shutdown_rx).await;
                LoopEvent::Shutdown
            }
        };

        match event {
            LoopEvent::Shutdown => break,
            LoopEvent::FsClosed => {
                fs_channel_open = false;
            }
            LoopEvent::FsChanged => {
                // Coalesce any burst of already-queued FS notifications.
                while fs_rx.try_recv().is_ok() {}
                debounce_deadline = Some(tokio::time::Instant::now() + cfg.debounce);
            }
            LoopEvent::TimerFired(ScheduledTimer::IdleTabSweep) => {
                run_idle_sweep().await;
                idle_sweep_deadline =
                    idle_sweep_interval.map(|d| tokio::time::Instant::now() + d);
            }
            LoopEvent::TimerFired(kind) => {
                match kind {
                    ScheduledTimer::Debounce => debounce_deadline = None,
                    ScheduledTimer::GraceFollowup => grace_followup_deadline = None,
                    ScheduledTimer::Fallback => fallback_deadline = None,
                    ScheduledTimer::IdleTabSweep => unreachable!(),
                }
                let res = run_sync_pass().await;
                apply_pass_outcome(
                    res,
                    &mut grace_followup_deadline,
                    &mut fallback_deadline,
                    &mut last_error,
                );
            }
        }
    }
}

/// Entrypoint for `gemini-web-acp watch-deletes`.
pub async fn run_watch_deletes_cli(args: &WatchDeletesArgs) -> Result<(), String> {
    let lock_path = watch_deletes_lock_path(&args.data_dir);

    if args.background {
        if FileLock::is_locked(&lock_path) {
            println!(
                "gemini-web-acp watch-deletes is already running (lock held: {}).",
                lock_path.display()
            );
            return Ok(());
        }
        spawn_watch_deletes_detached(args)?;
        println!(
            "Started gemini-web-acp watch-deletes in background (cdp={}, grace={}s, debounce={}ms, idle_tab_ttl={}s).",
            args.cdp_url, args.grace_secs, args.debounce_ms, args.idle_tab_ttl_secs
        );
        return Ok(());
    }

    let Some(_instance_lock) = FileLock::try_acquire(&lock_path)? else {
        println!(
            "gemini-web-acp watch-deletes is already running (lock held: {}); exiting.",
            lock_path.display()
        );
        return Ok(());
    };

    let Some(orca_db_path) = resolve_orca_db_path(args.orca_db_path.as_deref()) else {
        return Err(
            "Could not resolve Orca agent-session-domain.db path (set --orca-db or GEMINI_WEB_ACP_ORCA_DB)"
                .to_string(),
        );
    };

    if args.ensure_chrome {
        ensure_chrome_cdp_online(args).await;
    }

    let (fs_tx, fs_rx) = mpsc::unbounded_channel::<()>();
    let _watcher = DirectoryWatcher::start(orca_db_path.clone(), fs_tx)?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown_tx.send(true);
        }
    });

    let sync_args = SyncDeletesArgs {
        cdp_url: args.cdp_url.clone(),
        selectors_path: args.selectors_path.clone(),
        data_dir: args.data_dir.clone(),
        orca_db_path: Some(orca_db_path.clone()),
        dry_run: false,
        json: false,
        grace_secs: args.grace_secs,
        history: false,
        limit: DEFAULT_HISTORY_LIMIT,
    };

    let loop_cfg = WatchLoopConfig {
        debounce: Duration::from_millis(args.debounce_ms),
        fallback_interval: if args.fallback_interval_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(args.fallback_interval_secs))
        },
        run_initial_pass: true,
    };

    let idle_sweep_interval = if args.idle_tab_ttl_secs == 0 || args.idle_tab_sweep_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(args.idle_tab_sweep_secs))
    };

    let idle_cdp = CdpClient::new(args.cdp_url.clone());
    let idle_data_dir = args.data_dir.clone();
    let idle_ttl_secs = args.idle_tab_ttl_secs;
    let unmanaged_first_seen = Arc::new(Mutex::new(HashMap::<String, u64>::new()));

    let empty_busy = HashSet::new();
    run_watch_deletes_loop_with_idle_sweep(
        loop_cfg,
        idle_sweep_interval,
        fs_rx,
        shutdown_rx,
        || {
            let sync_args_ref = &sync_args;
            let busy_ref = &empty_busy;
            async move {
                execute_sync_deletes_with_trigger_and_lock_timeout(
                    sync_args_ref,
                    busy_ref,
                    DeleteTrigger::WatchDeletes,
                    Duration::from_secs(5),
                )
                .await
            }
        },
        || {
            let cdp_ref = &idle_cdp;
            let data_dir_ref = &idle_data_dir;
            let tracker = Arc::clone(&unmanaged_first_seen);
            async move {
                let mut map = tracker.lock().await;
                let _ = run_idle_tab_sweep_once(cdp_ref, data_dir_ref, idle_ttl_secs, &mut map).await;
            }
        },
    )
    .await;

    signal_task.abort();
    // `_watcher` and `_instance_lock` drop here cleanly, releasing OS resources and lock file.
    Ok(())
}

async fn ensure_chrome_cdp_online(args: &WatchDeletesArgs) {
    let cdp = CdpClient::new(args.cdp_url.clone());
    if cdp.version().await.is_ok() {
        return;
    }

    let launch_args = LaunchChromeArgs {
        cdp_url: args.cdp_url.clone(),
        data_dir: args.data_dir.clone(),
        chrome_path: None,
        url: GEMINI_APP_URL.to_string(),
        background: true,
    };
    if let Err(e) = run_launch_chrome(&launch_args).await {
        eprintln!(
            "[gemini-web-acp] watch-deletes: --ensure-chrome failed (fail-open, watcher stays alive): {}",
            e
        );
    }
}

fn spawn_watch_deletes_detached(args: &WatchDeletesArgs) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to resolve current executable path: {}", e))?;

    let mut cmd = StdCommand::new(&exe);
    cmd.arg("watch-deletes")
        .arg("--cdp-url")
        .arg(&args.cdp_url)
        .arg("--data-dir")
        .arg(&args.data_dir)
        .arg("--grace-secs")
        .arg(args.grace_secs.to_string())
        .arg("--debounce-ms")
        .arg(args.debounce_ms.to_string())
        .arg("--fallback-interval-secs")
        .arg(args.fallback_interval_secs.to_string())
        .arg("--idle-tab-ttl-secs")
        .arg(args.idle_tab_ttl_secs.to_string())
        .arg("--idle-tab-sweep-secs")
        .arg(args.idle_tab_sweep_secs.to_string());

    if let Some(ref db) = args.orca_db_path {
        cmd.arg("--orca-db").arg(db);
    }
    if let Some(ref sel) = args.selectors_path {
        cmd.arg("--selectors").arg(sel);
    }
    if args.ensure_chrome {
        cmd.arg("--ensure-chrome");
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to spawn background watch-deletes process: {}", e))?;
    Ok(())
}

/// OS-native watcher for the parent directory of Orca's `agent-session-domain.db`.
pub struct DirectoryWatcher {
    #[cfg(windows)]
    stop_event: win_watcher::SendHandle,
    #[cfg(not(windows))]
    stop_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DirectoryWatcher {
    pub fn start(db_path: PathBuf, tx: mpsc::UnboundedSender<()>) -> Result<Self, String> {
        let parent_dir = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                format!(
                    "Orca DB path '{}' has no parent directory to watch",
                    db_path.display()
                )
            })?;
        let db_file_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .ok_or_else(|| {
                format!(
                    "Orca DB path '{}' has no valid filename",
                    db_path.display()
                )
            })?;

        #[cfg(windows)]
        {
            win_watcher::start_windows_watcher(parent_dir, db_file_name, tx)
        }
        #[cfg(not(windows))]
        {
            non_win_watcher::start_polling_watcher(parent_dir, db_file_name, tx)
        }
    }
}

impl Drop for DirectoryWatcher {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            win_watcher::signal_stop(&self.stop_event);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            win_watcher::close_handle(&self.stop_event);
        }
        #[cfg(not(windows))]
        {
            self.stop_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(windows)]
mod win_watcher {
    use super::{matches_watched_db_filename, DirectoryWatcher};
    use std::ffi::OsStr;
    use std::os::raw::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    #[derive(Clone, Copy)]
    pub(super) struct SendHandle(pub(super) *mut c_void);
    unsafe impl Send for SendHandle {}
    unsafe impl Sync for SendHandle {}

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
    const FILE_NOTIFY_CHANGE_CREATION: u32 = 0x0000_0040;

    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn ResetEvent(h_event: *mut c_void) -> i32;
        fn ReadDirectoryChangesW(
            h_directory: *mut c_void,
            lp_buffer: *mut c_void,
            n_buffer_length: u32,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut Overlapped,
            lp_completion_routine: *mut c_void,
        ) -> i32;
        fn GetOverlappedResult(
            h_file: *mut c_void,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: *mut c_void, lp_overlapped: *mut Overlapped) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const *mut c_void,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(super) fn signal_stop(h: &SendHandle) {
        if !h.0.is_null() {
            unsafe {
                SetEvent(h.0);
            }
        }
    }

    pub(super) fn close_handle(h: &SendHandle) {
        if !h.0.is_null() && h.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(h.0);
            }
        }
    }

    pub(super) fn start_windows_watcher(
        parent_dir: PathBuf,
        db_file_name: String,
        tx: mpsc::UnboundedSender<()>,
    ) -> Result<DirectoryWatcher, String> {
        let stop_raw = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if stop_raw.is_null() {
            return Err("Failed to create Win32 stop event for directory watcher".to_string());
        }
        let stop_event = SendHandle(stop_raw);
        let thread_stop = stop_event;

        let handle = std::thread::Builder::new()
            .name("orca-db-fs-watcher".to_string())
            .spawn(move || {
                watch_loop_windows(parent_dir, db_file_name, tx, thread_stop);
            })
            .map_err(|e| {
                close_handle(&stop_event);
                format!("Failed to spawn directory watcher thread: {}", e)
            })?;

        Ok(DirectoryWatcher {
            stop_event,
            handle: Some(handle),
        })
    }

    fn wait_stop_or_timeout(stop_event: *mut c_void, ms: u32) -> bool {
        let res = unsafe { WaitForSingleObject(stop_event, ms) };
        res != WAIT_TIMEOUT
    }

    fn watch_loop_windows(
        parent_dir: PathBuf,
        db_file_name: String,
        tx: mpsc::UnboundedSender<()>,
        stop_event: SendHandle,
    ) {
        let io_event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if io_event.is_null() {
            return;
        }
        struct EventGuard(*mut c_void);
        impl Drop for EventGuard {
            fn drop(&mut self) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
        let _io_guard = EventGuard(io_event);

        let notify_filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_CREATION;

        // 4-byte aligned buffer (16 KiB) for FILE_NOTIFY_INFORMATION entries.
        let mut buf = vec![0u32; 4096];
        let buf_byte_len = (buf.len() * std::mem::size_of::<u32>()) as u32;
        let wide_dir = to_wide_null(parent_dir.as_os_str());
        let mut logged_open_err = false;

        loop {
            if wait_stop_or_timeout(stop_event.0, 0) {
                break;
            }

            let dir_handle = unsafe {
                CreateFileW(
                    wide_dir.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };

            if dir_handle == INVALID_HANDLE_VALUE || dir_handle.is_null() {
                if !logged_open_err {
                    eprintln!(
                        "[gemini-web-acp] watch-deletes: waiting for directory '{}' to become watchable",
                        parent_dir.display()
                    );
                    logged_open_err = true;
                }
                if wait_stop_or_timeout(stop_event.0, 1000) {
                    break;
                }
                continue;
            }
            logged_open_err = false;

            loop {
                unsafe {
                    ResetEvent(io_event);
                }
                let mut overlapped = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: io_event,
                };
                let mut bytes_returned: u32 = 0;

                let ok = unsafe {
                    ReadDirectoryChangesW(
                        dir_handle,
                        buf.as_mut_ptr() as *mut c_void,
                        buf_byte_len,
                        0, // non-recursive: parent directory only
                        notify_filter,
                        &mut bytes_returned,
                        &mut overlapped,
                        std::ptr::null_mut(),
                    )
                };

                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_IO_PENDING {
                        // Reopen handle after brief pause.
                        break;
                    }
                }

                let handles = [stop_event.0, io_event];
                let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    // Stop requested: cancel pending overlapped read and drain before freeing stack `overlapped`.
                    unsafe {
                        CancelIoEx(dir_handle, &mut overlapped);
                        let mut dummy: u32 = 0;
                        GetOverlappedResult(dir_handle, &mut overlapped, &mut dummy, 1);
                        CloseHandle(dir_handle);
                    }
                    return;
                } else if wait == WAIT_OBJECT_0 + 1 {
                    let mut transferred: u32 = 0;
                    let res = unsafe {
                        GetOverlappedResult(dir_handle, &mut overlapped, &mut transferred, 0)
                    };
                    if res != 0 {
                        let byte_slice = unsafe {
                            std::slice::from_raw_parts(
                                buf.as_ptr() as *const u8,
                                (transferred as usize).min(buf_byte_len as usize),
                            )
                        };
                        if transferred == 0 || buffer_has_matching_db_change(byte_slice, &db_file_name) {
                            if tx.send(()).is_err() {
                                unsafe {
                                    CloseHandle(dir_handle);
                                }
                                return;
                            }
                        }
                    } else {
                        let err = unsafe { GetLastError() };
                        if err == ERROR_NOTIFY_ENUM_DIR {
                            if tx.send(()).is_err() {
                                unsafe {
                                    CloseHandle(dir_handle);
                                }
                                return;
                            }
                        } else {
                            break;
                        }
                    }
                } else {
                    break;
                }
            }

            unsafe {
                CloseHandle(dir_handle);
            }
            if wait_stop_or_timeout(stop_event.0, 500) {
                break;
            }
        }
    }

    fn buffer_has_matching_db_change(bytes: &[u8], db_file_name: &str) -> bool {
        let mut offset = 0usize;
        while offset + 12 <= bytes.len() {
            let next_entry_offset = u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as usize;
            let file_name_len = u32::from_le_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
            ]) as usize;

            let name_start = offset + 12;
            let name_end = name_start.saturating_add(file_name_len);
            if name_end <= bytes.len() && file_name_len >= 2 {
                let mut utf16 = Vec::with_capacity(file_name_len / 2);
                for chunk in bytes[name_start..name_end].chunks_exact(2) {
                    utf16.push(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                let name = String::from_utf16_lossy(&utf16);
                if matches_watched_db_filename(&name, db_file_name) {
                    return true;
                }
            }

            if next_entry_offset == 0 {
                break;
            }
            offset = offset.saturating_add(next_entry_offset);
        }
        false
    }
}

#[cfg(not(windows))]
mod non_win_watcher {
    use super::DirectoryWatcher;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio::sync::mpsc;

    fn snapshot_db_files(parent: &Path, db_file_name: &str) -> Vec<(bool, u64, Option<SystemTime>)> {
        let names = [
            db_file_name.to_string(),
            format!("{}-wal", db_file_name),
            format!("{}-journal", db_file_name),
            format!("{}-shm", db_file_name),
        ];
        names
            .iter()
            .map(|n| match std::fs::metadata(parent.join(n)) {
                Ok(m) => (true, m.len(), m.modified().ok()),
                Err(_) => (false, 0, None),
            })
            .collect()
    }

    pub(super) fn start_polling_watcher(
        parent_dir: PathBuf,
        db_file_name: String,
        tx: mpsc::UnboundedSender<()>,
    ) -> Result<DirectoryWatcher, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let handle = std::thread::Builder::new()
            .name("orca-db-fs-watcher".to_string())
            .spawn(move || {
                let mut prev = snapshot_db_files(&parent_dir, &db_file_name);
                while !stop_clone.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(300));
                    if stop_clone.load(Ordering::SeqCst) {
                        break;
                    }
                    let curr = snapshot_db_files(&parent_dir, &db_file_name);
                    if curr != prev {
                        prev = curr;
                        if tx.send(()).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn directory watcher thread: {}", e))?;

        Ok(DirectoryWatcher {
            stop_flag,
            handle: Some(handle),
        })
    }
}
