use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

pub const COMPAT_VERSION: &str = "0.68.0";
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:9222";
pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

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
