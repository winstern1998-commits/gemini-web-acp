use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_SELECTORS_JSON: &str = include_str!("../selectors.json");

fn default_session_mode_tabs() -> Vec<String> {
    vec![
        "[role='tablist'][aria-label*='Conversation mode' i] [role='tab']".to_string(),
        "[role='tablist'][aria-label*='对话模式'] [role='tab']".to_string(),
        "[role='tablist'][aria-label*='模式'] [role='tab']".to_string(),
        "[role='tablist'] button[role='tab']".to_string(),
        "button[role='tab']".to_string(),
    ]
}

fn default_session_mode_aliases() -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    map.insert(
        "task".to_string(),
        vec!["task".to_string(), "任务".to_string()],
    );
    map.insert(
        "chat".to_string(),
        vec!["chat".to_string(), "对话".to_string(), "聊天".to_string()],
    );
    map
}

fn default_file_input() -> Vec<String> {
    vec![
        "[data-chat-composer-dock] input[type='file'][multiple]".to_string(),
        "input[type='file'][multiple]".to_string(),
        "[data-chat-composer-dock] input[type='file']".to_string(),
        "input[type='file']".to_string(),
    ]
}

fn default_upload_menu_button() -> Vec<String> {
    vec![
        "button[aria-label*='input menu' i]".to_string(),
        "button[aria-label*='upload' i]".to_string(),
        "button[aria-label*='上传']".to_string(),
    ]
}

fn default_attachment_preview() -> Vec<String> {
    vec![
        "[data-testid='attachment-tile']".to_string(),
        "[data-chat-composer-dock] img[src^='blob:']".to_string(),
        "[data-chat-composer-dock] button[aria-label^='Remove ']".to_string(),
    ]
}

fn default_thinking_steps() -> Vec<String> {
    vec![
        "[data-testid='spark-thinking-step']".to_string(),
        "[data-test-id='spark-thinking-step']".to_string(),
        "[data-testid='spark-thinking-steps'] [id$='-content'] p".to_string(),
        "[data-testid='spark-thinking-steps'] [id$='-content'] li".to_string(),
        "[data-testid='spark-thinking-steps'] [role='listitem']".to_string(),
        "[data-test-id='thought-step']".to_string(),
        ".thought-step".to_string(),
        ".timeline-step".to_string(),
        ".thoughts-content p".to_string(),
        ".thoughts-content li".to_string(),
    ]
}

fn default_completion_indicators() -> Vec<String> {
    vec![
        "[data-testid='chat-response-action-bar']".to_string(),
        "[data-test-id='chat-response-action-bar']".to_string(),
        "[data-testid='response-copy-button']".to_string(),
        "button[aria-label='Copy response']".to_string(),
        "message-actions".to_string(),
    ]
}

fn default_response_exclude_selectors() -> Vec<String> {
    vec![
        "[data-hide-from-message-actions]".to_string(),
        "[data-testid='elicitation']".to_string(),
        "[data-stream-block*='FollowUp']".to_string(),
        "[data-testid='chat-response-action-bar']".to_string(),
        "[data-testid='spark-thinking-steps']".to_string(),
        "[data-test-id='spark-thinking-steps']".to_string(),
        "section[data-test-id='confirmation-action-card']".to_string(),
        "section[data-testid='confirmation-action-card']".to_string(),
        "[data-test-id='confirmation-action-card']".to_string(),
        "[data-testid='confirmation-action-card']".to_string(),
        "[data-card-style='permission']".to_string(),
        "[data-test-id='confirmation-buttons-row']".to_string(),
        "[data-testid='confirmation-buttons-row']".to_string(),
        "[aria-hidden='true']".to_string(),
        "model-thoughts".to_string(),
        "button".to_string(),
    ]
}

fn default_confirmation_card_containers() -> Vec<String> {
    vec![
        "section[data-test-id='confirmation-action-card']".to_string(),
        "section[data-testid='confirmation-action-card']".to_string(),
        "[data-test-id='confirmation-action-card']".to_string(),
        "[data-testid='confirmation-action-card']".to_string(),
        "[data-card-style='permission']".to_string(),
    ]
}

fn default_confirmation_buttons_rows() -> Vec<String> {
    vec![
        "[data-test-id='confirmation-buttons-row']".to_string(),
        "[data-testid='confirmation-buttons-row']".to_string(),
    ]
}

fn default_confirmation_confirm_buttons() -> Vec<String> {
    vec![
        "button[data-test-id^='confirmation-primary-button']".to_string(),
        "button[data-testid^='confirmation-primary-button']".to_string(),
    ]
}

fn default_confirmation_cancel_buttons() -> Vec<String> {
    vec![
        "button[data-test-id^='confirmation-secondary-button']".to_string(),
        "button[data-testid^='confirmation-secondary-button']".to_string(),
    ]
}

fn default_confirmation_card_titles() -> Vec<String> {
    vec![
        "h3".to_string(),
        "h2".to_string(),
        "[data-test-id='confirmation-title']".to_string(),
        "[data-testid='confirmation-title']".to_string(),
        "[role='heading']".to_string(),
    ]
}

fn default_confirmation_card_bodies() -> Vec<String> {
    vec![
        "[data-test-id='confirmation-body']".to_string(),
        "[data-testid='confirmation-body']".to_string(),
    ]
}

fn default_confirmation_exclude_containers() -> Vec<String> {
    vec![
        "[data-testid='elicitation']".to_string(),
        "[data-test-id='elicitation']".to_string(),
        "[data-stream-block*='FollowUp']".to_string(),
        "[data-testid='chat-response-action-bar']".to_string(),
        "[data-test-id='chat-response-action-bar']".to_string(),
        "message-actions".to_string(),
    ]
}

fn default_confirmation_confirm_labels() -> Vec<String> {
    vec![
        "Confirm".to_string(),
        "Approve".to_string(),
        "Allow".to_string(),
        "Continue".to_string(),
        "确认".to_string(),
        "允许".to_string(),
        "继续".to_string(),
    ]
}

fn default_confirmation_cancel_labels() -> Vec<String> {
    vec![
        "Cancel".to_string(),
        "Decline".to_string(),
        "Reject".to_string(),
        "取消".to_string(),
        "拒绝".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectorsConfig {
    #[serde(default)]
    pub prompt_input: Vec<String>,
    #[serde(default)]
    pub send_button: Vec<String>,
    #[serde(default)]
    pub stop_button: Vec<String>,
    #[serde(default)]
    pub model_picker_button: Vec<String>,
    #[serde(default)]
    pub model_menu_items: Vec<String>,
    #[serde(default)]
    pub model_aliases: HashMap<String, Vec<String>>,
    #[serde(default = "default_session_mode_tabs")]
    pub session_mode_tabs: Vec<String>,
    #[serde(default = "default_session_mode_aliases")]
    pub session_mode_aliases: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub turn_containers: Vec<String>,
    #[serde(default)]
    pub thinking_container: Vec<String>,
    #[serde(default)]
    pub thinking_heading: Vec<String>,
    #[serde(default = "default_thinking_steps")]
    pub thinking_steps: Vec<String>,
    #[serde(default)]
    pub thinking_tool_badges: Vec<String>,
    #[serde(default)]
    pub thinking_complete_markers: Vec<String>,
    #[serde(default)]
    pub response_containers: Vec<String>,
    #[serde(default = "default_response_exclude_selectors")]
    pub response_exclude_selectors: Vec<String>,
    #[serde(default)]
    pub streaming_indicators: Vec<String>,
    #[serde(default = "default_completion_indicators")]
    pub completion_indicators: Vec<String>,
    #[serde(default = "default_file_input")]
    pub file_input: Vec<String>,
    #[serde(default = "default_upload_menu_button")]
    pub upload_menu_button: Vec<String>,
    #[serde(default = "default_attachment_preview")]
    pub attachment_preview: Vec<String>,
    #[serde(default)]
    pub auth_url_patterns: Vec<String>,
    #[serde(default)]
    pub auth_dom_selectors: Vec<String>,
    #[serde(default)]
    pub auth_text_markers: Vec<String>,
    #[serde(default = "default_confirmation_card_containers")]
    pub confirmation_card_containers: Vec<String>,
    #[serde(default = "default_confirmation_buttons_rows")]
    pub confirmation_buttons_rows: Vec<String>,
    #[serde(default = "default_confirmation_confirm_buttons")]
    pub confirmation_confirm_buttons: Vec<String>,
    #[serde(default = "default_confirmation_cancel_buttons")]
    pub confirmation_cancel_buttons: Vec<String>,
    #[serde(default = "default_confirmation_card_titles")]
    pub confirmation_card_titles: Vec<String>,
    #[serde(default = "default_confirmation_card_bodies")]
    pub confirmation_card_bodies: Vec<String>,
    #[serde(default = "default_confirmation_exclude_containers")]
    pub confirmation_exclude_containers: Vec<String>,
    #[serde(default = "default_confirmation_confirm_labels")]
    pub confirmation_confirm_labels: Vec<String>,
    #[serde(default = "default_confirmation_cancel_labels")]
    pub confirmation_cancel_labels: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedSelectors {
    pub config: SelectorsConfig,
    pub source: String,
}

impl SelectorsConfig {
    pub fn embedded_default() -> Result<Self, String> {
        serde_json::from_str(DEFAULT_SELECTORS_JSON)
            .map_err(|e| format!("Failed to parse embedded selectors.json: {}", e))
    }

    pub fn load(explicit_path: Option<&Path>, data_dir: &Path) -> Result<LoadedSelectors, String> {
        if let Some(path) = explicit_path {
            let content = std::fs::read_to_string(path).map_err(|e| {
                format!(
                    "Failed to read selectors file '{}': {}",
                    path.display(),
                    e
                )
            })?;
            let cfg: SelectorsConfig = serde_json::from_str(&content).map_err(|e| {
                format!(
                    "Failed to parse selectors JSON '{}': {}",
                    path.display(),
                    e
                )
            })?;
            return Ok(LoadedSelectors {
                config: cfg,
                source: path.display().to_string(),
            });
        }

        let user_override = data_dir.join("selectors.json");
        if user_override.exists() {
            let content = std::fs::read_to_string(&user_override).map_err(|e| {
                format!(
                    "Failed to read selectors override '{}': {}",
                    user_override.display(),
                    e
                )
            })?;
            let cfg: SelectorsConfig = serde_json::from_str(&content).map_err(|e| {
                format!(
                    "Failed to parse selectors override '{}': {}",
                    user_override.display(),
                    e
                )
            })?;
            return Ok(LoadedSelectors {
                config: cfg,
                source: user_override.display().to_string(),
            });
        }

        // Also check LOCALAPPDATA default path if data_dir differs
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let appdata_override = PathBuf::from(local_app_data)
                .join("gemini-web-acp")
                .join("selectors.json");
            if appdata_override != user_override && appdata_override.exists() {
                let content = std::fs::read_to_string(&appdata_override).map_err(|e| {
                    format!(
                        "Failed to read selectors override '{}': {}",
                        appdata_override.display(),
                        e
                    )
                })?;
                let cfg: SelectorsConfig = serde_json::from_str(&content).map_err(|e| {
                    format!(
                        "Failed to parse selectors override '{}': {}",
                        appdata_override.display(),
                        e
                    )
                })?;
                return Ok(LoadedSelectors {
                    config: cfg,
                    source: appdata_override.display().to_string(),
                });
            }
        }

        let cfg = Self::embedded_default()?;
        Ok(LoadedSelectors {
            config: cfg,
            source: "embedded default".to_string(),
        })
    }
}
