use crate::autostart::{
    DEFAULT_AUTOSTART_DELAY_SECS, DEFAULT_AUTOSTART_PORT, DEFAULT_AUTOSTART_TASK_NAME,
};
use crate::cdp::parse_http_host_port;
use crate::config::{
    default_data_dir, load_persisted_config, resolve_auto_sync_deletes, resolve_cdp_url,
    resolve_default_model, resolve_default_session_mode, resolve_idle_tab_ttl_secs,
    resolve_max_open_tabs, resolve_sync_delete_grace_secs, resolve_turn_idle_timeout_secs,
    resolve_turn_timeout_secs, AppConfig, DeliveryMode, ModelChoice, SessionMode,
};
use crate::delete_audit::DEFAULT_HISTORY_LIMIT;
use crate::watch_deletes::{
    DEFAULT_IDLE_TAB_SWEEP_SECS, DEFAULT_WATCH_DEBOUNCE_MS, DEFAULT_WATCH_FALLBACK_INTERVAL_SECS,
};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Version,
    Help(Option<String>),
    Acp(AcpArgs),
    LaunchChrome(LaunchChromeArgs),
    HideChrome(WindowControlArgs),
    ShowChrome(ShowChromeArgs),
    Doctor(DoctorArgs),
    Usage(UsageArgs),
    SyncDeletes(SyncDeletesArgs),
    WatchDeletes(WatchDeletesArgs),
    Autostart(AutostartArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpArgs {
    pub approval_mode: Option<String>,
    pub cdp_url: String,
    pub delivery_mode: DeliveryMode,
    pub default_model: ModelChoice,
    pub default_session_mode: SessionMode,
    pub selectors_path: Option<PathBuf>,
    pub workspace_contexts_path: Option<PathBuf>,
    pub workspace_context_enabled: bool,
    pub env_bridge_node: Option<String>,
    pub env_per_turn_prefix: Option<String>,
    pub data_dir: PathBuf,
    pub mock: bool,
    pub auto_launch: bool,
    pub turn_timeout_secs: u64,
    pub turn_idle_timeout_secs: u64,
    pub max_open_tabs: usize,
    pub auto_sync_deletes: bool,
}

impl From<AcpArgs> for AppConfig {
    fn from(a: AcpArgs) -> Self {
        Self {
            cdp_url: a.cdp_url,
            delivery_mode: a.delivery_mode,
            default_model: a.default_model,
            default_session_mode: a.default_session_mode,
            selectors_path: a.selectors_path,
            workspace_contexts_path: a.workspace_contexts_path,
            workspace_context_enabled: a.workspace_context_enabled,
            env_bridge_node: a.env_bridge_node,
            env_per_turn_prefix: a.env_per_turn_prefix,
            data_dir: a.data_dir,
            mock: a.mock,
            auto_launch: a.auto_launch,
            turn_timeout_secs: a.turn_timeout_secs,
            turn_idle_timeout_secs: a.turn_idle_timeout_secs,
            max_open_tabs: a.max_open_tabs,
            auto_sync_deletes: a.auto_sync_deletes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchChromeArgs {
    pub cdp_url: String,
    pub data_dir: PathBuf,
    pub chrome_path: Option<PathBuf>,
    pub url: String,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowControlArgs {
    pub cdp_url: String,
    pub data_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowChromeArgs {
    pub cdp_url: String,
    pub data_dir: PathBuf,
    pub session: Option<String>,
    /// Additional candidate session IDs (when `--session` is repeated, e.g. multi-chat Bot folders).
    pub candidate_sessions: Vec<String>,
    pub url: Option<String>,
    pub cwd: Option<String>,
    // Assumption: ORCA-A06 (see docs/ORCA_ASSUMPTIONS.md)
    pub worktree: Option<String>,
    pub orca_db_path: Option<PathBuf>,
    pub orca_profile_db_path: Option<PathBuf>,
    pub json: bool,
    pub require_target: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorArgs {
    pub cdp_url: String,
    pub default_session_mode: SessionMode,
    pub turn_timeout_secs: u64,
    pub turn_idle_timeout_secs: u64,
    pub selectors_path: Option<PathBuf>,
    pub workspace_contexts_path: Option<PathBuf>,
    pub workspace_context_enabled: bool,
    pub env_bridge_node: Option<String>,
    pub env_per_turn_prefix: Option<String>,
    pub data_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageArgs {
    pub cdp_url: String,
    pub selectors_path: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub json: bool,
    pub cached: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDeletesArgs {
    pub cdp_url: String,
    pub selectors_path: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub orca_db_path: Option<PathBuf>,
    pub dry_run: bool,
    pub json: bool,
    pub grace_secs: u64,
    pub history: bool,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchDeletesArgs {
    pub cdp_url: String,
    pub selectors_path: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub orca_db_path: Option<PathBuf>,
    pub grace_secs: u64,
    pub debounce_ms: u64,
    pub fallback_interval_secs: u64,
    pub idle_tab_ttl_secs: u64,
    pub idle_tab_sweep_secs: u64,
    pub ensure_chrome: bool,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartArgs {
    pub action: AutostartAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartAction {
    Install(AutostartInstallArgs),
    Uninstall(AutostartUninstallArgs),
    Status(AutostartStatusArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartInstallArgs {
    pub data_dir: PathBuf,
    pub port: u16,
    pub delay_secs: u64,
    pub no_watch_deletes: bool,
    pub task_name: String,
    pub exe_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartUninstallArgs {
    pub data_dir: PathBuf,
    pub task_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatusArgs {
    pub data_dir: PathBuf,
    pub task_name: String,
    pub port: u16,
    pub json: bool,
}

fn parse_port(val: &str) -> Result<u16, String> {
    val.parse::<u16>()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("Invalid --port value '{}': expected 1..=65535", val))
}

fn resolve_autostart_port(
    cli_port: Option<u16>,
    cli_cdp_url: Option<&str>,
    env_cdp_url: Option<&str>,
    data_dir: &Path,
) -> u16 {
    if let Some(p) = cli_port {
        return p;
    }
    if let Some(u) = cli_cdp_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok((_, p)) = parse_http_host_port(u) {
            return p;
        }
    }
    if let Some(u) = env_cdp_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok((_, p)) = parse_http_host_port(u) {
            return p;
        }
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(u) = cfg.cdp_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok((_, p)) = parse_http_host_port(u) {
                return p;
            }
        }
    }
    DEFAULT_AUTOSTART_PORT
}

pub fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    let tokens = if raw.is_empty() { &[][..] } else { &raw[1..] };

    let env_cdp = std::env::var("GEMINI_WEB_ACP_CDP_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let env_delivery = match std::env::var("GEMINI_WEB_ACP_DELIVERY_MODE") {
        Ok(v) if !v.trim().is_empty() => DeliveryMode::parse(&v)?,
        _ => DeliveryMode::Stream,
    };

    let env_model = match std::env::var("GEMINI_WEB_ACP_DEFAULT_MODEL") {
        Ok(v) if !v.trim().is_empty() => Some(ModelChoice::parse(&v)?),
        _ => None,
    };

    let env_session_mode = match std::env::var("GEMINI_WEB_ACP_SESSION_MODE") {
        Ok(v) if !v.trim().is_empty() => Some(SessionMode::parse(&v)?),
        _ => None,
    };

    let env_workspace_contexts = std::env::var("GEMINI_WEB_ACP_WORKSPACE_CONTEXTS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    let env_bridge_node = std::env::var("GEMINI_WEB_ACP_BRIDGE_NODE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let env_per_turn_prefix = std::env::var("GEMINI_WEB_ACP_PER_TURN_PREFIX")
        .ok()
        .map(|s| s.trim().to_string());

    let env_auto_launch = match std::env::var("GEMINI_WEB_ACP_AUTO_LAUNCH") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    };

    let env_turn_timeout = std::env::var("GEMINI_WEB_ACP_TURN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0);

    let env_turn_idle_timeout = std::env::var("GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());

    let env_max_tabs = std::env::var("GEMINI_WEB_ACP_MAX_OPEN_TABS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0);

    let env_auto_sync_deletes = std::env::var("GEMINI_WEB_ACP_AUTO_SYNC_DELETES")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        });

    let env_grace_secs = std::env::var("GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());

    let env_idle_tab_ttl_secs = std::env::var("GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());

    let mut cli_cdp_url: Option<String> = None;
    let mut cli_port: Option<u16> = None;
    let mut delivery_mode = env_delivery;
    let mut cli_default_model: Option<ModelChoice> = None;
    let mut cli_session_mode: Option<SessionMode> = None;
    let mut selectors_path: Option<PathBuf> = None;
    let mut workspace_contexts_path: Option<PathBuf> = env_workspace_contexts;
    let mut workspace_context_enabled = true;
    let mut data_dir = default_data_dir();
    let mut mock = false;
    let mut auto_launch = env_auto_launch;
    let mut cli_turn_timeout_secs: Option<u64> = None;
    let mut cli_turn_idle_timeout_secs: Option<u64> = None;
    let mut cli_max_tabs: Option<usize> = None;
    let mut acp_flag = false;
    let mut approval_mode: Option<String> = None;
    let mut chrome_path: Option<PathBuf> = None;
    let mut cli_url: Option<String> = None;
    let mut cli_sessions: Vec<String> = Vec::new();
    let mut cli_cwd: Option<String> = None;
    let mut cli_worktree: Option<String> = None;
    let mut background = false;
    let mut json_flag = false;
    let mut require_target_flag = false;
    let mut cached_flag = false;
    let mut dry_run_flag = false;
    let mut history_flag = false;
    let mut history_limit = DEFAULT_HISTORY_LIMIT;
    let mut orca_db_path: Option<PathBuf> = None;
    let mut orca_profile_db_path: Option<PathBuf> = None;
    let mut cli_grace_secs: Option<u64> = None;
    let mut cli_auto_sync_deletes: Option<bool> = None;
    let mut debounce_ms = DEFAULT_WATCH_DEBOUNCE_MS;
    let mut fallback_interval_secs = DEFAULT_WATCH_FALLBACK_INTERVAL_SECS;
    let mut cli_idle_tab_ttl_secs: Option<u64> = None;
    let mut idle_tab_sweep_secs = DEFAULT_IDLE_TAB_SWEEP_SECS;
    let mut ensure_chrome = false;
    let mut delay_secs = DEFAULT_AUTOSTART_DELAY_SECS;
    let mut no_watch_deletes = false;
    let mut task_name = DEFAULT_AUTOSTART_TASK_NAME.to_string();
    let mut exe_path: Option<PathBuf> = None;
    let mut subcommand: Option<String> = None;
    let mut autostart_subaction: Option<String> = None;

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "-V" | "--version" => return Ok(Command::Version),
            "-h" | "--help" => return Ok(Command::Help(subcommand)),
            "--acp" | "--experimental-acp" => {
                acp_flag = true;
            }
            "--mock" => {
                mock = true;
            }
            "--no-auto-launch" => {
                auto_launch = false;
            }
            "--turn-timeout-secs" => {
                let val = next_val(tokens, &mut i, "--turn-timeout-secs")?;
                cli_turn_timeout_secs = Some(
                    val.parse::<u64>()
                        .ok()
                        .filter(|&v| v > 0)
                        .ok_or_else(|| format!("Invalid --turn-timeout-secs value '{}'", val))?,
                );
            }
            "--turn-idle-timeout-secs" => {
                let val = next_val(tokens, &mut i, "--turn-idle-timeout-secs")?;
                cli_turn_idle_timeout_secs = Some(val.parse::<u64>().map_err(|_| {
                    format!("Invalid --turn-idle-timeout-secs value '{}'", val)
                })?);
            }
            "--max-open-tabs" => {
                let val = next_val(tokens, &mut i, "--max-open-tabs")?;
                cli_max_tabs = Some(
                    val.parse::<usize>()
                        .ok()
                        .filter(|&v| v > 0)
                        .ok_or_else(|| format!("Invalid --max-open-tabs value '{}'", val))?,
                );
            }
            "--approval-mode" => {
                let val = next_val(tokens, &mut i, "--approval-mode")?;
                approval_mode = Some(val);
            }
            "--cdp-url" => {
                cli_cdp_url = Some(next_val(tokens, &mut i, "--cdp-url")?);
            }
            "--port" => {
                let val = next_val(tokens, &mut i, "--port")?;
                cli_port = Some(parse_port(&val)?);
            }
            "--delivery-mode" => {
                let val = next_val(tokens, &mut i, "--delivery-mode")?;
                delivery_mode = DeliveryMode::parse(&val)?;
            }
            "--default-model" => {
                let val = next_val(tokens, &mut i, "--default-model")?;
                cli_default_model = Some(ModelChoice::parse(&val)?);
            }
            "--session-mode" => {
                let val = next_val(tokens, &mut i, "--session-mode")?;
                cli_session_mode = Some(SessionMode::parse(&val)?);
            }
            "--selectors" => {
                let val = next_val(tokens, &mut i, "--selectors")?;
                selectors_path = Some(PathBuf::from(val));
            }
            "--workspace-contexts" => {
                let val = next_val(tokens, &mut i, "--workspace-contexts")?;
                workspace_contexts_path = Some(PathBuf::from(val));
            }
            "--no-workspace-context" => {
                workspace_context_enabled = false;
            }
            "--data-dir" => {
                let val = next_val(tokens, &mut i, "--data-dir")?;
                data_dir = PathBuf::from(val);
            }
            "--chrome-path" => {
                let val = next_val(tokens, &mut i, "--chrome-path")?;
                chrome_path = Some(PathBuf::from(val));
            }
            "--url" => {
                cli_url = Some(next_val(tokens, &mut i, "--url")?);
            }
            "--session" => {
                cli_sessions.push(next_val(tokens, &mut i, "--session")?);
            }
            "--cwd" => {
                cli_cwd = Some(next_val(tokens, &mut i, "--cwd")?);
            }
            "--worktree" => {
                cli_worktree = Some(next_val(tokens, &mut i, "--worktree")?);
            }
            "--background" => {
                background = true;
            }
            "--json" => {
                json_flag = true;
            }
            "--require-target" => {
                require_target_flag = true;
            }
            "--cached" => {
                cached_flag = true;
            }
            "--dry-run" => {
                dry_run_flag = true;
            }
            "--history" => {
                history_flag = true;
            }
            "--limit" => {
                let val = next_val(tokens, &mut i, "--limit")?;
                history_limit = val
                    .parse::<usize>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| format!("Invalid --limit value '{}'", val))?;
            }
            "--orca-db" => {
                let val = next_val(tokens, &mut i, "--orca-db")?;
                orca_db_path = Some(PathBuf::from(val));
            }
            "--orca-profile-db" => {
                let val = next_val(tokens, &mut i, "--orca-profile-db")?;
                orca_profile_db_path = Some(PathBuf::from(val));
            }
            "--grace-secs" => {
                let val = next_val(tokens, &mut i, "--grace-secs")?;
                cli_grace_secs = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("Invalid --grace-secs value '{}'", val))?,
                );
            }
            "--debounce-ms" => {
                let val = next_val(tokens, &mut i, "--debounce-ms")?;
                debounce_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --debounce-ms value '{}'", val))?;
            }
            "--fallback-interval-secs" => {
                let val = next_val(tokens, &mut i, "--fallback-interval-secs")?;
                fallback_interval_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --fallback-interval-secs value '{}'", val))?;
            }
            "--idle-tab-ttl-secs" => {
                let val = next_val(tokens, &mut i, "--idle-tab-ttl-secs")?;
                cli_idle_tab_ttl_secs = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("Invalid --idle-tab-ttl-secs value '{}'", val))?,
                );
            }
            "--idle-tab-sweep-secs" => {
                let val = next_val(tokens, &mut i, "--idle-tab-sweep-secs")?;
                idle_tab_sweep_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --idle-tab-sweep-secs value '{}'", val))?;
            }
            "--ensure-chrome" => {
                ensure_chrome = true;
            }
            "--delay-secs" => {
                let val = next_val(tokens, &mut i, "--delay-secs")?;
                delay_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --delay-secs value '{}'", val))?;
            }
            "--no-watch-deletes" => {
                no_watch_deletes = true;
            }
            "--task-name" => {
                let val = next_val(tokens, &mut i, "--task-name")?;
                if val.trim().is_empty() {
                    return Err("Invalid --task-name: must not be empty".to_string());
                }
                task_name = val;
            }
            "--exe-path" => {
                let val = next_val(tokens, &mut i, "--exe-path")?;
                if val.trim().is_empty() {
                    return Err("Invalid --exe-path: must not be empty".to_string());
                }
                exe_path = Some(PathBuf::from(val));
            }
            "--no-auto-sync-deletes" => {
                cli_auto_sync_deletes = Some(false);
            }
            "--auto-sync-deletes" => {
                cli_auto_sync_deletes = Some(true);
            }
            "launch-chrome" if subcommand.is_none() => {
                subcommand = Some("launch-chrome".to_string());
            }
            "hide-chrome" if subcommand.is_none() => {
                subcommand = Some("hide-chrome".to_string());
            }
            "show-chrome" if subcommand.is_none() => {
                subcommand = Some("show-chrome".to_string());
            }
            "doctor" if subcommand.is_none() => {
                subcommand = Some("doctor".to_string());
            }
            "usage" if subcommand.is_none() => {
                subcommand = Some("usage".to_string());
            }
            "sync-deletes" if subcommand.is_none() => {
                subcommand = Some("sync-deletes".to_string());
            }
            "watch-deletes" if subcommand.is_none() => {
                subcommand = Some("watch-deletes".to_string());
            }
            "autostart" if subcommand.is_none() => {
                subcommand = Some("autostart".to_string());
            }
            "install" | "uninstall" | "status"
                if subcommand.as_deref() == Some("autostart") && autostart_subaction.is_none() =>
            {
                autostart_subaction = Some(tok.to_string());
            }
            other => {
                if let Some((flag, val)) = other.split_once('=') {
                    match flag {
                        "--approval-mode" => approval_mode = Some(val.to_string()),
                        "--cdp-url" => cli_cdp_url = Some(val.to_string()),
                        "--port" => cli_port = Some(parse_port(val)?),
                        "--delivery-mode" => delivery_mode = DeliveryMode::parse(val)?,
                        "--default-model" => cli_default_model = Some(ModelChoice::parse(val)?),
                        "--session-mode" => cli_session_mode = Some(SessionMode::parse(val)?),
                        "--selectors" => selectors_path = Some(PathBuf::from(val)),
                        "--workspace-contexts" => {
                            workspace_contexts_path = Some(PathBuf::from(val));
                        }
                        "--data-dir" => data_dir = PathBuf::from(val),
                        "--chrome-path" => chrome_path = Some(PathBuf::from(val)),
                        "--url" => cli_url = Some(val.to_string()),
                        "--session" => cli_sessions.push(val.to_string()),
                        "--cwd" => cli_cwd = Some(val.to_string()),
                        "--worktree" => cli_worktree = Some(val.to_string()),
                        "--orca-db" => orca_db_path = Some(PathBuf::from(val)),
                        "--orca-profile-db" => orca_profile_db_path = Some(PathBuf::from(val)),
                        "--grace-secs" => {
                            cli_grace_secs = Some(
                                val.parse::<u64>()
                                    .map_err(|_| format!("Invalid --grace-secs value '{}'", val))?,
                            );
                        }
                        "--debounce-ms" => {
                            debounce_ms = val
                                .parse::<u64>()
                                .map_err(|_| format!("Invalid --debounce-ms value '{}'", val))?;
                        }
                        "--fallback-interval-secs" => {
                            fallback_interval_secs = val.parse::<u64>().map_err(|_| {
                                format!("Invalid --fallback-interval-secs value '{}'", val)
                            })?;
                        }
                        "--idle-tab-ttl-secs" => {
                            cli_idle_tab_ttl_secs = Some(val.parse::<u64>().map_err(|_| {
                                format!("Invalid --idle-tab-ttl-secs value '{}'", val)
                            })?);
                        }
                        "--idle-tab-sweep-secs" => {
                            idle_tab_sweep_secs = val.parse::<u64>().map_err(|_| {
                                format!("Invalid --idle-tab-sweep-secs value '{}'", val)
                            })?;
                        }
                        "--delay-secs" => {
                            delay_secs = val
                                .parse::<u64>()
                                .map_err(|_| format!("Invalid --delay-secs value '{}'", val))?;
                        }
                        "--task-name" => {
                            if val.trim().is_empty() {
                                return Err("Invalid --task-name: must not be empty".to_string());
                            }
                            task_name = val.to_string();
                        }
                        "--exe-path" => {
                            if val.trim().is_empty() {
                                return Err("Invalid --exe-path: must not be empty".to_string());
                            }
                            exe_path = Some(PathBuf::from(val));
                        }
                        "--limit" => {
                            history_limit = val
                                .parse::<usize>()
                                .ok()
                                .filter(|&v| v > 0)
                                .ok_or_else(|| format!("Invalid --limit value '{}'", val))?;
                        }
                        "--turn-timeout-secs" => {
                            cli_turn_timeout_secs = Some(
                                val.parse::<u64>()
                                    .ok()
                                    .filter(|&v| v > 0)
                                    .ok_or_else(|| {
                                        format!("Invalid --turn-timeout-secs value '{}'", val)
                                    })?,
                            );
                        }
                        "--turn-idle-timeout-secs" => {
                            cli_turn_idle_timeout_secs = Some(val.parse::<u64>().map_err(|_| {
                                format!("Invalid --turn-idle-timeout-secs value '{}'", val)
                            })?);
                        }
                        "--max-open-tabs" => {
                            cli_max_tabs = Some(
                                val.parse::<usize>()
                                    .ok()
                                    .filter(|&v| v > 0)
                                    .ok_or_else(|| {
                                        format!("Invalid --max-open-tabs value '{}'", val)
                                    })?,
                            );
                        }
                        _ => {
                            eprintln!(
                                "[gemini-web-acp] ignoring unknown passthrough flag: {}",
                                other
                            );
                        }
                    }
                } else if other.starts_with('-') {
                    // Gracefully ignore unknown Orca passthrough flags (and any non-flag value that follows)
                    eprintln!(
                        "[gemini-web-acp] ignoring unknown passthrough flag: {}",
                        other
                    );
                    if i + 1 < tokens.len()
                        && !tokens[i + 1].starts_with('-')
                        && !matches!(
                            tokens[i + 1].as_str(),
                            "launch-chrome"
                                | "hide-chrome"
                                | "show-chrome"
                                | "doctor"
                                | "usage"
                                | "sync-deletes"
                                | "watch-deletes"
                                | "autostart"
                        )
                    {
                        i += 1;
                    }
                } else if subcommand.as_deref() == Some("autostart")
                    && autostart_subaction.is_none()
                {
                    return Err(format!(
                        "Unknown autostart action '{}': expected 'install', 'uninstall', or 'status'",
                        other
                    ));
                } else {
                    eprintln!(
                        "[gemini-web-acp] ignoring unknown positional arg: {}",
                        other
                    );
                }
            }
        }
        i += 1;
    }

    let cdp_url = if let Some(port) = cli_port {
        format!("http://127.0.0.1:{}", port)
    } else {
        resolve_cdp_url(cli_cdp_url.as_deref(), env_cdp.as_deref(), &data_dir)
    };
    let max_open_tabs = resolve_max_open_tabs(cli_max_tabs, env_max_tabs, &data_dir);
    let default_model = resolve_default_model(cli_default_model, env_model, &data_dir);
    let default_session_mode =
        resolve_default_session_mode(cli_session_mode, env_session_mode, &data_dir);
    let turn_timeout_secs =
        resolve_turn_timeout_secs(cli_turn_timeout_secs, env_turn_timeout, &data_dir);
    let turn_idle_timeout_secs =
        resolve_turn_idle_timeout_secs(cli_turn_idle_timeout_secs, env_turn_idle_timeout, &data_dir);
    let auto_sync_deletes =
        resolve_auto_sync_deletes(cli_auto_sync_deletes, env_auto_sync_deletes, &data_dir);
    let grace_secs = resolve_sync_delete_grace_secs(cli_grace_secs, env_grace_secs, &data_dir);
    let idle_tab_ttl_secs =
        resolve_idle_tab_ttl_secs(cli_idle_tab_ttl_secs, env_idle_tab_ttl_secs, &data_dir);

    match subcommand.as_deref() {
        Some("launch-chrome") => Ok(Command::LaunchChrome(LaunchChromeArgs {
            cdp_url,
            data_dir,
            chrome_path,
            url: cli_url.unwrap_or_else(|| crate::config::GEMINI_APP_URL.to_string()),
            background,
        })),
        Some("hide-chrome") => Ok(Command::HideChrome(WindowControlArgs {
            cdp_url,
            data_dir,
        })),
        Some("show-chrome") => Ok(Command::ShowChrome(ShowChromeArgs {
            cdp_url,
            data_dir,
            session: cli_sessions.first().cloned(),
            candidate_sessions: cli_sessions,
            url: cli_url,
            cwd: cli_cwd,
            worktree: cli_worktree,
            orca_db_path,
            orca_profile_db_path,
            json: json_flag,
            require_target: require_target_flag,
        })),
        Some("doctor") => Ok(Command::Doctor(DoctorArgs {
            cdp_url,
            default_session_mode,
            turn_timeout_secs,
            turn_idle_timeout_secs,
            selectors_path,
            workspace_contexts_path,
            workspace_context_enabled,
            env_bridge_node,
            env_per_turn_prefix,
            data_dir,
        })),
        Some("usage") => Ok(Command::Usage(UsageArgs {
            cdp_url,
            selectors_path,
            data_dir,
            json: json_flag,
            cached: cached_flag,
        })),
        Some("sync-deletes") => Ok(Command::SyncDeletes(SyncDeletesArgs {
            cdp_url,
            selectors_path,
            data_dir,
            orca_db_path,
            dry_run: dry_run_flag,
            json: json_flag,
            grace_secs,
            history: history_flag,
            limit: history_limit,
        })),
        Some("watch-deletes") => Ok(Command::WatchDeletes(WatchDeletesArgs {
            cdp_url,
            selectors_path,
            data_dir,
            orca_db_path,
            grace_secs,
            debounce_ms,
            fallback_interval_secs,
            idle_tab_ttl_secs,
            idle_tab_sweep_secs,
            ensure_chrome,
            background,
        })),
        Some("autostart") => {
            let port = resolve_autostart_port(
                cli_port,
                cli_cdp_url.as_deref(),
                env_cdp.as_deref(),
                &data_dir,
            );
            let action = match autostart_subaction.as_deref() {
                Some("install") => AutostartAction::Install(AutostartInstallArgs {
                    data_dir,
                    port,
                    delay_secs,
                    no_watch_deletes,
                    task_name,
                    exe_path,
                }),
                Some("uninstall") => AutostartAction::Uninstall(AutostartUninstallArgs {
                    data_dir,
                    task_name,
                }),
                Some("status") => AutostartAction::Status(AutostartStatusArgs {
                    data_dir,
                    task_name,
                    port,
                    json: json_flag,
                }),
                None => {
                    return Err(
                        "Missing autostart action: expected 'install', 'uninstall', or 'status' (run 'gemini-web-acp autostart --help')"
                            .to_string(),
                    );
                }
                Some(other) => {
                    return Err(format!(
                        "Unknown autostart action '{}': expected 'install', 'uninstall', or 'status'",
                        other
                    ));
                }
            };
            Ok(Command::Autostart(AutostartArgs { action }))
        }
        _ => {
            let _ = acp_flag;
            Ok(Command::Acp(AcpArgs {
                approval_mode,
                cdp_url,
                delivery_mode,
                default_model,
                default_session_mode,
                selectors_path,
                workspace_contexts_path,
                workspace_context_enabled,
                env_bridge_node,
                env_per_turn_prefix,
                data_dir,
                mock,
                auto_launch: auto_launch && !mock,
                turn_timeout_secs,
                turn_idle_timeout_secs,
                max_open_tabs,
                auto_sync_deletes,
            }))
        }
    }
}

fn next_val(tokens: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    if *i + 1 >= tokens.len() {
        return Err(format!("Missing value for {}", flag));
    }
    *i += 1;
    Ok(tokens[*i].clone())
}

pub fn help_text_for(topic: Option<&str>) -> &'static str {
    match topic {
        Some("show-chrome") => SHOW_CHROME_HELP,
        Some("watch-deletes") => WATCH_DELETES_HELP,
        Some("autostart") => AUTOSTART_HELP,
        Some("sync-deletes") => SYNC_DELETES_HELP,
        _ => help_text(),
    }
}

const SHOW_CHROME_HELP: &str = r#"gemini-web-acp show-chrome - Restore dedicated Chrome and focus/open a Gemini Web session tab

USAGE:
  gemini-web-acp show-chrome [OPTIONS]

OPTIONS:
  -h, --help                         Print this help message
      --worktree <ID>                Resolve active tab from Orca profile-state.db for this worktree (or "active")
      --session <ID>                 Focus/open tab for matching orca_session_id or internal session_id
      --url <URL_OR_CHAT_ID>         Explicit Gemini conversation URL or bare chat ID
      --cwd <PATH>                   Fallback: match most recently updated session with URL for this workspace path
      --require-target               Do not show Chrome if no matching session with a valid conversation URL resolves
      --orca-db <PATH>               Override Orca agent-session-domain.db path (env: GEMINI_WEB_ACP_ORCA_DB)
      --orca-profile-db <PATH>       Override Orca profile-state.db path (env: GEMINI_WEB_ACP_ORCA_PROFILE_DB)
      --json                         Output machine-readable JSON result
      --port <PORT>                  Chrome CDP port on 127.0.0.1 (overrides --cdp-url/config.json)
      --cdp-url <URL>                Chrome CDP HTTP URL (default: from config.json or http://127.0.0.1:9222)
      --data-dir <PATH>              Persistent state directory (default: %LOCALAPPDATA%\gemini-web-acp)
"#;

const WATCH_DELETES_HELP: &str = r#"gemini-web-acp watch-deletes - Watch Orca's SQLite DB and sync deleted chats to Gemini Web

USAGE:
  gemini-web-acp watch-deletes [OPTIONS]

OPTIONS:
  -h, --help                         Print this help message
      --grace-secs <SECS>            Grace window for confirmed missing sessions (default: 15)
      --debounce-ms <MS>             Debounce window coalescing SQLite writes (default: 3000)
      --fallback-interval-secs <N>   Periodic fallback sweep interval; 0 disables (default: 300)
      --idle-tab-ttl-secs <SECS>     Auto-close idle conversation tabs after N seconds; 0 disables (default: 300, env: GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS)
      --idle-tab-sweep-secs <SECS>   Periodic idle-tab sweep interval; 0 disables (default: 60)
      --ensure-chrome                Probe CDP on startup; if offline, launch dedicated Chrome in --background
      --background                   Re-spawn detached with no console window and exit 0 (idempotent)
      --orca-db <PATH>               Override Orca agent-session-domain.db path (env: GEMINI_WEB_ACP_ORCA_DB)
      --port <PORT>                  Chrome CDP port on 127.0.0.1 (overrides --cdp-url/config.json)
      --cdp-url <URL>                Chrome CDP HTTP URL (default: from config.json or http://127.0.0.1:9222)
      --data-dir <PATH>              Persistent state directory (default: %LOCALAPPDATA%\gemini-web-acp)
      --selectors <PATH>             Override DOM selectors JSON file
"#;

const AUTOSTART_HELP: &str = r#"gemini-web-acp autostart - Manage silent logon autostart for Chrome CDP and watch-deletes

USAGE:
  gemini-web-acp autostart install [OPTIONS]
  gemini-web-acp autostart uninstall [--task-name <NAME>] [--data-dir <PATH>]
  gemini-web-acp autostart status [--task-name <NAME>] [--port <PORT>] [--json] [--data-dir <PATH>]

ACTIONS:
  install                            Generate silent launcher scripts and register logon Scheduled Task (Windows)
  uninstall                          Unregister Scheduled Task (idempotent) and remove generated launcher scripts
  status                             Show task state, launcher files, live CDP reachability, and watch-deletes state

OPTIONS:
  -h, --help                         Print this help message
      --port <PORT>                  Dedicated Chrome CDP port (default: config.json port or 9223)
      --delay-secs <SECS>            Logon trigger delay in seconds (default: 8)
      --no-watch-deletes             Only autostart dedicated Chrome; skip launching watch-deletes
      --task-name <NAME>             Windows Scheduled Task name (default: Orca-GeminiWeb-Autostart)
      --exe-path <PATH>              Override gemini-web-acp executable path (default: current exe)
      --data-dir <PATH>              Persistent state directory (default: %LOCALAPPDATA%\gemini-web-acp)
      --json                         (status) Output machine-readable JSON
"#;

const SYNC_DELETES_HELP: &str = r#"gemini-web-acp sync-deletes - Reconcile deleted Orca sessions or inspect delete audit history

USAGE:
  gemini-web-acp sync-deletes [--dry-run] [--json] [--grace-secs <SECS>] [OPTIONS]
  gemini-web-acp sync-deletes --history [--limit <N>] [--json] [--data-dir <PATH>]

OPTIONS:
  -h, --help                         Print this help message
      --dry-run                      Report candidates without deleting or writing audit records
      --grace-secs <SECS>            Grace window for confirmed missing sessions (default: 15)
      --orca-db <PATH>               Override Orca agent-session-domain.db path (env: GEMINI_WEB_ACP_ORCA_DB)
      --history                      Read-only view of persistent delete audit log (sync-deletes.jsonl)
      --limit <N>                    Number of recent audit records to show with --history (default: 20)
      --json                         Output machine-readable JSON
      --port <PORT>                  Chrome CDP port on 127.0.0.1
      --cdp-url <URL>                Chrome CDP HTTP URL (default: from config.json or http://127.0.0.1:9222)
      --data-dir <PATH>              Persistent state directory (default: %LOCALAPPDATA%\gemini-web-acp)
      --selectors <PATH>             Override DOM selectors JSON file
"#;

pub fn help_text() -> &'static str {
    r#"gemini-web-acp - Wrap Gemini Web as an ACP v1 stdio JSON-RPC 2.0 agent

USAGE:
  gemini-web-acp --acp [OPTIONS]
  gemini-web-acp launch-chrome [--background] [OPTIONS]
  gemini-web-acp hide-chrome [OPTIONS]
  gemini-web-acp show-chrome [--session <ID>] [--url <URL>] [--cwd <PATH>] [--require-target] [--json] [OPTIONS]
  gemini-web-acp doctor [OPTIONS]
  gemini-web-acp usage [--json] [--cached] [OPTIONS]
  gemini-web-acp sync-deletes [--dry-run] [--json] [--grace-secs <SECS>] [OPTIONS]
  gemini-web-acp sync-deletes --history [--limit <N>] [--json] [OPTIONS]
  gemini-web-acp watch-deletes [--background] [--ensure-chrome] [OPTIONS]
  gemini-web-acp autostart <install|uninstall|status> [OPTIONS]
  gemini-web-acp --version

OPTIONS:
  -V, --version                     Print Orca-compatible version string
  -h, --help                        Print this help message (use `<subcommand> --help` for details)
      --acp                         Run ACP v1 stdio JSON-RPC 2.0 server
      --approval-mode <MODE>        Accepted for Orca compatibility (ignored)
      --cdp-url <URL>               Chrome CDP HTTP URL (default: http://127.0.0.1:9222, env: GEMINI_WEB_ACP_CDP_URL)
      --port <PORT>                 Chrome CDP port on 127.0.0.1
      --delivery-mode <stream|final> Output delivery mode (default: stream, env: GEMINI_WEB_ACP_DELIVERY_MODE)
      --default-model <helium|neon|carbon> Default Gemini Web model (default: neon, env: GEMINI_WEB_ACP_DEFAULT_MODEL)
      --session-mode <task|chat>    Default Gemini Web conversation mode for new chats (default: task, env: GEMINI_WEB_ACP_SESSION_MODE)
      --selectors <PATH>            Override DOM selectors JSON file
      --workspace-contexts <PATH>   Optional workspace context rules JSON (env: GEMINI_WEB_ACP_WORKSPACE_CONTEXTS)
      --no-workspace-context        Disable all workspace context & per-turn prefix injection
                                    (env defaults: GEMINI_WEB_ACP_BRIDGE_NODE, GEMINI_WEB_ACP_PER_TURN_PREFIX)
      --data-dir <PATH>             Persistent data directory (default: %LOCALAPPDATA%\gemini-web-acp, env: GEMINI_WEB_ACP_DATA_DIR)
      --background                  (launch-chrome / watch-deletes) Run in background without console/taskbar window
      --no-auto-launch              Disable automatic background Chrome launch (env: GEMINI_WEB_ACP_AUTO_LAUNCH=0)
      --turn-timeout-secs <SECS>      Max total seconds per turn (default: 3600, env: GEMINI_WEB_ACP_TURN_TIMEOUT_SECS)
      --turn-idle-timeout-secs <SECS> Max idle seconds without new progress; 0 disables (default: 600, env: GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS)
      --max-open-tabs <N>           Max managed Gemini tabs before LRU recycling (default: 6, env: GEMINI_WEB_ACP_MAX_OPEN_TABS)
      --grace-secs <SECS>           (sync-deletes / watch-deletes) Grace window for confirmed sessions (default: 15)
      --history                     (sync-deletes) Read-only view of persistent delete audit log (sync-deletes.jsonl)
      --limit <N>                   (sync-deletes --history) Number of recent audit records to show (default: 20)
      --mock                        Run built-in mock backend without Chrome

SUBCOMMANDS:
  launch-chrome                     Launch Chrome with persistent profile & remote debugging
  hide-chrome                       Move dedicated Chrome window off-screen and remove from taskbar/Alt+Tab
  show-chrome                       Restore dedicated Chrome window and optionally focus/open a session tab
  doctor                            Check Chrome CDP connectivity, tabs, and login state
  usage                             Fetch (or read --cached) Gemini Web usage limits (--json)
  sync-deletes                      Reconcile deleted Orca sessions or inspect audit log (--dry-run, --history, --limit, --json)
  watch-deletes                     Watch Orca's SQLite DB and sync deleted chats in near real time
  autostart                         Install, uninstall, or inspect silent logon autostart (Chrome + watch-deletes)
"#
}
