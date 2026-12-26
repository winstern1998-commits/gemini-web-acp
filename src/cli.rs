use crate::config::{
    default_data_dir, resolve_auto_sync_deletes, resolve_cdp_url, resolve_default_model,
    resolve_default_session_mode, resolve_max_open_tabs, resolve_turn_idle_timeout_secs,
    resolve_turn_timeout_secs, AppConfig, DeliveryMode, ModelChoice, SessionMode,
};
use crate::delete_audit::DEFAULT_HISTORY_LIMIT;
use crate::sync_deletes::DEFAULT_SYNC_DELETE_GRACE_SECS;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Version,
    Help,
    Acp(AcpArgs),
    LaunchChrome(LaunchChromeArgs),
    HideChrome(WindowControlArgs),
    ShowChrome(WindowControlArgs),
    Doctor(DoctorArgs),
    Usage(UsageArgs),
    SyncDeletes(SyncDeletesArgs),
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

    let mut cli_cdp_url: Option<String> = None;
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
    let mut launch_url = crate::config::GEMINI_APP_URL.to_string();
    let mut background = false;
    let mut json_flag = false;
    let mut cached_flag = false;
    let mut dry_run_flag = false;
    let mut history_flag = false;
    let mut history_limit = DEFAULT_HISTORY_LIMIT;
    let mut orca_db_path: Option<PathBuf> = None;
    let mut grace_secs = DEFAULT_SYNC_DELETE_GRACE_SECS;
    let mut cli_auto_sync_deletes: Option<bool> = None;
    let mut subcommand: Option<String> = None;

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "-V" | "--version" => return Ok(Command::Version),
            "-h" | "--help" => return Ok(Command::Help),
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
                launch_url = next_val(tokens, &mut i, "--url")?;
            }
            "--background" => {
                background = true;
            }
            "--json" => {
                json_flag = true;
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
            "--grace-secs" => {
                let val = next_val(tokens, &mut i, "--grace-secs")?;
                grace_secs = val
                    .parse::<u64>()
                    .map_err(|_| format!("Invalid --grace-secs value '{}'", val))?;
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
            other => {
                if let Some((flag, val)) = other.split_once('=') {
                    match flag {
                        "--approval-mode" => approval_mode = Some(val.to_string()),
                        "--cdp-url" => cli_cdp_url = Some(val.to_string()),
                        "--delivery-mode" => delivery_mode = DeliveryMode::parse(val)?,
                        "--default-model" => cli_default_model = Some(ModelChoice::parse(val)?),
                        "--session-mode" => cli_session_mode = Some(SessionMode::parse(val)?),
                        "--selectors" => selectors_path = Some(PathBuf::from(val)),
                        "--workspace-contexts" => {
                            workspace_contexts_path = Some(PathBuf::from(val));
                        }
                        "--data-dir" => data_dir = PathBuf::from(val),
                        "--chrome-path" => chrome_path = Some(PathBuf::from(val)),
                        "--url" => launch_url = val.to_string(),
                        "--orca-db" => orca_db_path = Some(PathBuf::from(val)),
                        "--grace-secs" => {
                            grace_secs = val
                                .parse::<u64>()
                                .map_err(|_| format!("Invalid --grace-secs value '{}'", val))?;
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
                        && tokens[i + 1] != "launch-chrome"
                        && tokens[i + 1] != "hide-chrome"
                        && tokens[i + 1] != "show-chrome"
                        && tokens[i + 1] != "doctor"
                        && tokens[i + 1] != "usage"
                        && tokens[i + 1] != "sync-deletes"
                    {
                        i += 1;
                    }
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

    let cdp_url = resolve_cdp_url(cli_cdp_url.as_deref(), env_cdp.as_deref(), &data_dir);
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

    match subcommand.as_deref() {
        Some("launch-chrome") => Ok(Command::LaunchChrome(LaunchChromeArgs {
            cdp_url,
            data_dir,
            chrome_path,
            url: launch_url,
            background,
        })),
        Some("hide-chrome") => Ok(Command::HideChrome(WindowControlArgs {
            cdp_url,
            data_dir,
        })),
        Some("show-chrome") => Ok(Command::ShowChrome(WindowControlArgs {
            cdp_url,
            data_dir,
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

pub fn help_text() -> &'static str {
    r#"gemini-web-acp - Wrap Gemini Web as an ACP v1 stdio JSON-RPC 2.0 agent

USAGE:
  gemini-web-acp --acp [OPTIONS]
  gemini-web-acp launch-chrome [--background] [OPTIONS]
  gemini-web-acp hide-chrome [OPTIONS]
  gemini-web-acp show-chrome [OPTIONS]
  gemini-web-acp doctor [OPTIONS]
  gemini-web-acp usage [--json] [--cached] [OPTIONS]
  gemini-web-acp sync-deletes [--dry-run] [--json] [--grace-secs <SECS>] [OPTIONS]
  gemini-web-acp sync-deletes --history [--limit <N>] [--json] [OPTIONS]
  gemini-web-acp --version

OPTIONS:
  -V, --version                     Print Orca-compatible version string
  -h, --help                        Print this help message
      --acp                         Run ACP v1 stdio JSON-RPC 2.0 server
      --approval-mode <MODE>        Accepted for Orca compatibility (ignored)
      --cdp-url <URL>               Chrome CDP HTTP URL (default: http://127.0.0.1:9222, env: GEMINI_WEB_ACP_CDP_URL)
      --delivery-mode <stream|final> Output delivery mode (default: stream, env: GEMINI_WEB_ACP_DELIVERY_MODE)
      --default-model <helium|neon|carbon> Default Gemini Web model (default: neon, env: GEMINI_WEB_ACP_DEFAULT_MODEL)
      --session-mode <task|chat>    Default Gemini Web conversation mode for new chats (default: task, env: GEMINI_WEB_ACP_SESSION_MODE)
      --selectors <PATH>            Override DOM selectors JSON file
      --workspace-contexts <PATH>   Optional workspace context rules JSON (env: GEMINI_WEB_ACP_WORKSPACE_CONTEXTS)
      --no-workspace-context        Disable all workspace context & per-turn prefix injection
                                    (env defaults: GEMINI_WEB_ACP_BRIDGE_NODE, GEMINI_WEB_ACP_PER_TURN_PREFIX)
      --data-dir <PATH>             Persistent data directory (default: %LOCALAPPDATA%\gemini-web-acp)
      --background                  (launch-chrome) Hide dedicated Chrome off-taskbar once CDP is ready
      --no-auto-launch              Disable automatic background Chrome launch (env: GEMINI_WEB_ACP_AUTO_LAUNCH=0)
      --turn-timeout-secs <SECS>      Max total seconds per turn (default: 3600, env: GEMINI_WEB_ACP_TURN_TIMEOUT_SECS)
      --turn-idle-timeout-secs <SECS> Max idle seconds without new progress; 0 disables (default: 600, env: GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS)
      --max-open-tabs <N>           Max managed Gemini tabs before LRU recycling (default: 6, env: GEMINI_WEB_ACP_MAX_OPEN_TABS)
      --history                     (sync-deletes) Read-only view of persistent delete audit log (sync-deletes.jsonl)
      --limit <N>                   (sync-deletes --history) Number of recent audit records to show (default: 20)
      --mock                        Run built-in mock backend without Chrome

SUBCOMMANDS:
  launch-chrome                     Launch Chrome with persistent profile & remote debugging
  hide-chrome                       Move dedicated Chrome window off-screen and remove from taskbar/Alt+Tab
  show-chrome                       Restore dedicated Chrome window onto the desktop for login/inspection
  doctor                            Check Chrome CDP connectivity, tabs, and login state
  usage                             Fetch (or read --cached) Gemini Web usage limits (--json)
  sync-deletes                      Reconcile deleted Orca sessions or inspect audit log (--dry-run, --history, --limit, --json)
"#
}
