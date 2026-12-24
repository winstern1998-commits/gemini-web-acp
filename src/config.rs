use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const COMPAT_VERSION: &str = "0.68.0";
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:9222";
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 900;
pub const DEFAULT_MAX_OPEN_TABS: usize = 6;
pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_open_tabs: Option<usize>,
}

pub fn load_persisted_config(data_dir: &Path) -> Option<PersistedConfig> {
    let path = data_dir.join("config.json");
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_persisted_cdp_url(data_dir: &Path, cdp_url: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "Failed to create data directory '{}': {}",
            data_dir.display(),
            e
        )
    })?;
    let path = data_dir.join("config.json");
    let mut cfg = load_persisted_config(data_dir).unwrap_or_default();
    cfg.cdp_url = Some(cdp_url.trim().to_string());
    let json = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("Failed to serialize config.json: {}", e))?;
    std::fs::write(&path, json).map_err(|e| {
        format!(
            "Failed to write config file '{}': {}",
            path.display(),
            e
        )
    })?;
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

pub fn is_local_port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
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

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub cdp_url: String,
    pub delivery_mode: DeliveryMode,
    pub default_model: ModelChoice,
    pub selectors_path: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub mock: bool,
    pub auto_launch: bool,
    pub turn_timeout_secs: u64,
    pub max_open_tabs: usize,
}

pub fn default_data_dir() -> PathBuf {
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

pub fn build_config_options(current_model: ModelChoice) -> Value {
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
        }
    ])
}

pub fn version_string() -> String {
    format!("{} (gemini-web-acp {})", COMPAT_VERSION, CRATE_VERSION)
}
