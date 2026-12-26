use crate::lock::{atomic_replace_file, FileLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

pub const COMPAT_VERSION: &str = "0.68.0";
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:9222";
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 3600;
pub const DEFAULT_TURN_IDLE_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_MAX_OPEN_TABS: usize = 6;
pub const DEFAULT_IDLE_TAB_TTL_SECS: u64 = 300;
pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_open_tabs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<ModelChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_session_mode: Option<SessionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_idle_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(default = "default_true")]
    pub auto_sync_deletes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_delete_grace_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_tab_ttl_secs: Option<u64>,
}

impl Default for PersistedConfig {
    fn default() -> Self {
        Self {
            cdp_url: None,
            max_open_tabs: None,
            default_model: None,
            default_session_mode: None,
            turn_timeout_secs: None,
            turn_idle_timeout_secs: None,
            binary_path: None,
            auto_sync_deletes: true,
            sync_delete_grace_secs: None,
            idle_tab_ttl_secs: None,
        }
    }
}

pub fn load_persisted_config(data_dir: &Path) -> Option<PersistedConfig> {
    let path = data_dir.join("config.json");
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_persisted_cdp_url(data_dir: &Path, cdp_url: &str) -> Result<PathBuf, String> {
    update_persisted_config(data_dir, |cfg| {
        cfg.cdp_url = Some(cdp_url.trim().to_string());
    })
}

pub fn save_persisted_session_mode(
    data_dir: &Path,
    session_mode: SessionMode,
) -> Result<PathBuf, String> {
    update_persisted_config(data_dir, |cfg| {
        cfg.default_session_mode = Some(session_mode);
    })
}

pub fn save_persisted_binary_path(data_dir: &Path, binary_path: &Path) -> Result<PathBuf, String> {
    let normalized = binary_path.to_string_lossy().trim().to_string();
    if normalized.is_empty() {
        return Err("Refusing to persist empty binary_path".to_string());
    }
    if let Some(existing) = load_persisted_config(data_dir) {
        if existing.binary_path.as_deref() == Some(normalized.as_str()) {
            return Ok(data_dir.join("config.json"));
        }
    }
    update_persisted_config(data_dir, |cfg| {
        cfg.binary_path = Some(normalized);
    })
}

pub fn persist_current_exe_path(data_dir: &Path) {
    if let Ok(exe) = std::env::current_exe() {
        if let Err(e) = save_persisted_binary_path(data_dir, &exe) {
            eprintln!(
                "[gemini-web-acp] warning: failed to persist binary_path to config.json: {}",
                e
            );
        }
    }
}

fn update_persisted_config<F>(data_dir: &Path, mutator: F) -> Result<PathBuf, String>
where
    F: FnOnce(&mut PersistedConfig),
{
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "Failed to create data directory '{}': {}",
            data_dir.display(),
            e
        )
    })?;
    let _lock = FileLock::acquire(data_dir.join("config.lock"), Duration::from_secs(5))?;
    let path = data_dir.join("config.json");
    let mut cfg = load_persisted_config(data_dir).unwrap_or_default();
    mutator(&mut cfg);
    let json = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("Failed to serialize config.json: {}", e))?;
    let tmp = data_dir.join(format!("config.{}.tmp", Uuid::new_v4()));
    std::fs::write(&tmp, json).map_err(|e| {
        format!(
            "Failed to write temp config file '{}': {}",
            tmp.display(),
            e
        )
    })?;
    atomic_replace_file(&tmp, &path)?;
    Ok(path)
}

/// Resolve CDP URL with priority:
/// 1. explicit `--cdp-url` CLI flag
/// 2. `GEMINI_WEB_ACP_CDP_URL` environment variable
/// 3. `<data_dir>/config.json` (`cdp_url`)
/// 4. default `http://127.0.0.1:9222`
pub fn resolve_cdp_url(
    cli_cdp_url: Option<&str>,
    env_cdp_url: Option<&str>,
    data_dir: &Path,
) -> String {
    if let Some(u) = cli_cdp_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    if let Some(u) = env_cdp_url.map(str::trim).filter(|s| !s.is_empty()) {
        return u.to_string();
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(u) = cfg.cdp_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return u.to_string();
        }
    }
    DEFAULT_CDP_URL.to_string()
}

/// Resolve `max_open_tabs` with priority:
/// 1. explicit `--max-open-tabs` CLI flag
/// 2. `GEMINI_WEB_ACP_MAX_OPEN_TABS` environment variable
/// 3. `<data_dir>/config.json` (`max_open_tabs`)
/// 4. default `6`
pub fn resolve_max_open_tabs(
    cli_val: Option<usize>,
    env_val: Option<usize>,
    data_dir: &Path,
) -> usize {
    if let Some(n) = cli_val.filter(|&v| v > 0) {
        return n;
    }
    if let Some(n) = env_val.filter(|&v| v > 0) {
        return n;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(n) = cfg.max_open_tabs.filter(|&v| v > 0) {
            return n;
        }
    }
    DEFAULT_MAX_OPEN_TABS
}

/// Resolve `default_model` with priority:
/// 1. explicit `--default-model` CLI flag
/// 2. `GEMINI_WEB_ACP_DEFAULT_MODEL` environment variable
/// 3. `<data_dir>/config.json` (`default_model`)
/// 4. default `ModelChoice::Neon`
pub fn resolve_default_model(
    cli_val: Option<ModelChoice>,
    env_val: Option<ModelChoice>,
    data_dir: &Path,
) -> ModelChoice {
    if let Some(m) = cli_val {
        return m;
    }
    if let Some(m) = env_val {
        return m;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(m) = cfg.default_model {
            return m;
        }
    }
    ModelChoice::Neon
}

/// Resolve `default_session_mode` with priority:
/// 1. explicit `--session-mode` CLI flag
/// 2. `GEMINI_WEB_ACP_SESSION_MODE` environment variable
/// 3. `<data_dir>/config.json` (`default_session_mode`)
/// 4. default `SessionMode::Task`
pub fn resolve_default_session_mode(
    cli_val: Option<SessionMode>,
    env_val: Option<SessionMode>,
    data_dir: &Path,
) -> SessionMode {
    if let Some(m) = cli_val {
        return m;
    }
    if let Some(m) = env_val {
        return m;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(m) = cfg.default_session_mode {
            return m;
        }
    }
    SessionMode::Task
}

/// Resolve `turn_timeout_secs` (hard total wall-clock cap per turn) with priority:
/// 1. explicit `--turn-timeout-secs` CLI flag (`> 0`)
/// 2. `GEMINI_WEB_ACP_TURN_TIMEOUT_SECS` environment variable (`> 0`)
/// 3. `<data_dir>/config.json` (`turn_timeout_secs`, `> 0`)
/// 4. default `3600` (60 minutes)
pub fn resolve_turn_timeout_secs(
    cli_val: Option<u64>,
    env_val: Option<u64>,
    data_dir: &Path,
) -> u64 {
    if let Some(n) = cli_val.filter(|&v| v > 0) {
        return n;
    }
    if let Some(n) = env_val.filter(|&v| v > 0) {
        return n;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(n) = cfg.turn_timeout_secs.filter(|&v| v > 0) {
            return n;
        }
    }
    DEFAULT_TURN_TIMEOUT_SECS
}

/// Resolve `turn_idle_timeout_secs` (activity-based idle timeout per turn) with priority:
/// 1. explicit `--turn-idle-timeout-secs` CLI flag (`0` disables idle timeout)
/// 2. `GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS` environment variable (`0` disables idle timeout)
/// 3. `<data_dir>/config.json` (`turn_idle_timeout_secs`; `0` disables idle timeout)
/// 4. default `600` (10 minutes)
pub fn resolve_turn_idle_timeout_secs(
    cli_val: Option<u64>,
    env_val: Option<u64>,
    data_dir: &Path,
) -> u64 {
    if let Some(n) = cli_val {
        return n;
    }
    if let Some(n) = env_val {
        return n;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(n) = cfg.turn_idle_timeout_secs {
            return n;
        }
    }
    DEFAULT_TURN_IDLE_TIMEOUT_SECS
}

/// Resolve `auto_sync_deletes` with priority:
/// 1. explicit `--auto-sync-deletes` / `--no-auto-sync-deletes` CLI flag
/// 2. `GEMINI_WEB_ACP_AUTO_SYNC_DELETES` environment variable
/// 3. `<data_dir>/config.json` (`auto_sync_deletes`)
/// 4. default `true`
pub fn resolve_auto_sync_deletes(
    cli_val: Option<bool>,
    env_val: Option<bool>,
    data_dir: &Path,
) -> bool {
    if let Some(v) = cli_val {
        return v;
    }
    if let Some(v) = env_val {
        return v;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        return cfg.auto_sync_deletes;
    }
    true
}

/// Resolve `sync_delete_grace_secs` with priority:
/// 1. explicit `--grace-secs` CLI flag
/// 2. `GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS` environment variable
/// 3. `<data_dir>/config.json` (`sync_delete_grace_secs`)
/// 4. default `15` seconds
pub fn resolve_sync_delete_grace_secs(
    cli_val: Option<u64>,
    env_val: Option<u64>,
    data_dir: &Path,
) -> u64 {
    if let Some(v) = cli_val {
        return v;
    }
    if let Some(v) = env_val {
        return v;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(v) = cfg.sync_delete_grace_secs {
            return v;
        }
    }
    crate::sync_deletes::DEFAULT_SYNC_DELETE_GRACE_SECS
}

/// Resolve `idle_tab_ttl_secs` (automatic idle tab auto-close TTL in seconds) with priority:
/// 1. explicit `--idle-tab-ttl-secs` CLI flag (`0` disables idle tab closing)
/// 2. `GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS` environment variable (`0` disables)
/// 3. `<data_dir>/config.json` (`idle_tab_ttl_secs`; `0` disables)
/// 4. default `300` seconds (5 minutes)
pub fn resolve_idle_tab_ttl_secs(
    cli_val: Option<u64>,
    env_val: Option<u64>,
    data_dir: &Path,
) -> u64 {
    if let Some(v) = cli_val {
        return v;
    }
    if let Some(v) = env_val {
        return v;
    }
    if let Some(cfg) = load_persisted_config(data_dir) {
        if let Some(v) = cfg.idle_tab_ttl_secs {
            return v;
        }
    }
    DEFAULT_IDLE_TAB_TTL_SECS
}

/// Pick an available local TCP port for Chrome CDP.
/// Checks `preferred_port` first; if occupied, scans starting at 9223 up to 9322.
pub fn pick_available_cdp_port(preferred_port: u16) -> u16 {
    if is_local_port_free(preferred_port) {
        return preferred_port;
    }
    for port in 9223u16..=9322u16 {
        if port != preferred_port && is_local_port_free(port) {
            return port;
        }
    }
    preferred_port
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpListenerEntry {
    pub addr: IpAddr,
    pub port: u16,
}

/// Pure helper: returns true if any listening socket entry occupies localhost on `port`
/// (wildcard `0.0.0.0` / `[::]` or loopback `127.0.0.1` / `[::1]`).
pub fn tcp_table_has_local_listener(entries: &[TcpListenerEntry], port: u16) -> bool {
    entries.iter().any(|e| {
        e.port == port
            && match e.addr {
                IpAddr::V4(ip) => ip.is_unspecified() || ip.is_loopback(),
                IpAddr::V6(ip) => ip.is_unspecified() || ip.is_loopback(),
            }
    })
}

/// Check whether `port` is genuinely free on localhost (`127.0.0.1`, `[::1]`, and wildcard
/// `0.0.0.0` / `[::]` listeners) WITHOUT ever binding a wildcard `0.0.0.0` socket
/// (which triggers Windows Defender Firewall popups on freshly compiled binaries).
pub fn is_local_port_free(port: u16) -> bool {
    #[cfg(windows)]
    {
        if let Some(entries) = windows_tcp_listener_entries() {
            if tcp_table_has_local_listener(&entries, port) {
                return false;
            }
        }
    }

    let probe_timeout = Duration::from_millis(80);
    let v4_loopback = SocketAddr::from(([127, 0, 0, 1], port));
    if TcpStream::connect_timeout(&v4_loopback, probe_timeout).is_ok() {
        return false;
    }
    let v6_loopback = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
    if TcpStream::connect_timeout(&v6_loopback, probe_timeout).is_ok() {
        return false;
    }
    // Loopback-only binds never trigger Windows Defender Firewall popups
    if TcpListener::bind(("127.0.0.1", port)).is_err() {
        return false;
    }
    match TcpListener::bind(("::1", port)) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::AddrInUse => return false,
        Err(_) => {} // IPv6 disabled or unavailable on host
    }
    true
}

#[cfg(windows)]
fn windows_tcp_listener_entries() -> Option<Vec<TcpListenerEntry>> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const MIB_TCP_STATE_LISTEN: u32 = 2;
    const NO_ERROR: u32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        uc_local_addr: [u8; 16],
        dw_local_scope_id: u32,
        dw_local_port: u32,
        uc_remote_addr: [u8; 16],
        dw_remote_scope_id: u32,
        dw_remote_port: u32,
        dw_state: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut u8,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    /// Returns a 4-byte-aligned buffer (`Vec<u32>`) plus its valid byte length.
    fn query_table(af: u32) -> Option<(Vec<u32>, usize)> {
        let mut size: u32 = 0;
        let first = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if first != ERROR_INSUFFICIENT_BUFFER && first != NO_ERROR {
            return None;
        }
        if size == 0 {
            return Some((Vec::new(), 0));
        }
        for _ in 0..3 {
            let words = (size as usize).div_ceil(4);
            let mut buf = vec![0u32; words];
            let mut actual_size = (words * 4) as u32;
            let res = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr() as *mut u8,
                    &mut actual_size,
                    0,
                    af,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if res == NO_ERROR {
                return Some((buf, (actual_size as usize).min(words * 4)));
            }
            if res != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
            size = actual_size;
        }
        None
    }

    let mut out = Vec::new();
    let mut any_ok = false;

    if let Some((buf, byte_len)) = query_table(AF_INET) {
        any_ok = true;
        if byte_len >= 4 {
            let count = buf[0] as usize;
            let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
            let max_rows = (byte_len - 4) / row_size;
            let base = buf.as_ptr() as *const u8;
            for i in 0..count.min(max_rows) {
                let offset = 4 + i * row_size;
                let row = unsafe {
                    std::ptr::read_unaligned(base.add(offset) as *const MibTcpRowOwnerPid)
                };
                if row.dw_state != MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let addr = IpAddr::V4(Ipv4Addr::from(row.dw_local_addr.to_ne_bytes()));
                let port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
                out.push(TcpListenerEntry { addr, port });
            }
        }
    }

    if let Some((buf, byte_len)) = query_table(AF_INET6) {
        any_ok = true;
        if byte_len >= 4 {
            let count = buf[0] as usize;
            let row_size = std::mem::size_of::<MibTcp6RowOwnerPid>();
            let max_rows = (byte_len - 4) / row_size;
            let base = buf.as_ptr() as *const u8;
            for i in 0..count.min(max_rows) {
                let offset = 4 + i * row_size;
                let row = unsafe {
                    std::ptr::read_unaligned(base.add(offset) as *const MibTcp6RowOwnerPid)
                };
                if row.dw_state != MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let addr = IpAddr::V6(Ipv6Addr::from(row.uc_local_addr));
                let port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
                out.push(TcpListenerEntry { addr, port });
            }
        }
    }

    if any_ok {
        Some(out)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryMode {
    Stream,
    Final,
}

impl DeliveryMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stream" => Ok(Self::Stream),
            "final" => Ok(Self::Final),
            other => Err(format!(
                "Invalid delivery mode '{}': expected 'stream' or 'final'",
                other
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Final => "final",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelChoice {
    Helium,
    Neon,
    Carbon,
}

impl ModelChoice {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "helium" => Ok(Self::Helium),
            "neon" => Ok(Self::Neon),
            "carbon" => Ok(Self::Carbon),
            other => Err(format!(
                "Invalid model '{}': expected 'helium', 'neon', or 'carbon'",
                other
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Helium => "helium",
            Self::Neon => "neon",
            Self::Carbon => "carbon",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Helium => "Helium - Everyday help",
            Self::Neon => "Neon - Deeper analysis",
            Self::Carbon => "Carbon - Code and complex work",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    #[default]
    Task,
    Chat,
}

impl SessionMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "task" => Ok(Self::Task),
            "chat" => Ok(Self::Chat),
            other => Err(format!(
                "Invalid session mode '{}': expected 'task' or 'chat'",
                other
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Chat => "chat",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Task => "Task",
            Self::Chat => "Chat",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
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

pub fn default_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("GEMINI_WEB_ACP_DATA_DIR") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit.trim());
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return PathBuf::from(local_app_data).join("gemini-web-acp");
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".gemini-web-acp");
        }
    }
    PathBuf::from(".gemini-web-acp")
}

pub fn build_config_options(current_model: ModelChoice, current_session_mode: SessionMode) -> Value {
    json!([
        {
            "id": "model",
            "name": "Model",
            "description": "Gemini Web model mode",
            "category": "model",
            "type": "select",
            "currentValue": current_model.as_str(),
            "options": [
                {
                    "value": "helium",
                    "name": "Helium - Everyday help",
                    "description": "Everyday help"
                },
                {
                    "value": "neon",
                    "name": "Neon - Deeper analysis",
                    "description": "Deeper analysis"
                },
                {
                    "value": "carbon",
                    "name": "Carbon - Code and complex work",
                    "description": "Code and complex work"
                }
            ]
        },
        {
            "id": "session_mode",
            "name": "Session Mode",
            "description": "Gemini Web conversation mode for new chats (Task or Chat)",
            "category": "mode",
            "type": "select",
            "currentValue": current_session_mode.as_str(),
            "options": [
                {
                    "value": "task",
                    "name": "Task",
                    "description": "Task mode (default)"
                },
                {
                    "value": "chat",
                    "name": "Chat",
                    "description": "Standard conversational chat mode"
                }
            ]
        }
    ])
}

pub fn version_string() -> String {
    format!("{} (gemini-web-acp {})", COMPAT_VERSION, CRATE_VERSION)
}
