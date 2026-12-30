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

fn default_thinking_container() -> Vec<String> {
    vec![
        "[data-testid='spark-thinking-steps']".to_string(),
        "[data-test-id='spark-thinking-steps']".to_string(),
        "spark-thinking-steps".to_string(),
        ".spark-thinking-container".to_string(),
        "model-thoughts".to_string(),
        ".thoughts-container".to_string(),
        "[data-test-id='thoughts-container']".to_string(),
        ".thought-process".to_string(),
        ".thinking-timeline".to_string(),
        "thoughts-container".to_string(),
    ]
}

fn default_thinking_heading() -> Vec<String> {
    vec![
        "[data-testid='spark-thinking-steps-header']".to_string(),
        "[data-test-id='spark-thinking-steps-header']".to_string(),
        ".thinking-header".to_string(),
        ".thoughts-header-button".to_string(),
        "[data-test-id='thoughts-header']".to_string(),
        ".thought-summary-heading".to_string(),
        "summary".to_string(),
    ]
}

fn default_thinking_steps() -> Vec<String> {
    vec![
        "[data-testid='spark-thinking-step']".to_string(),
        "[data-test-id='spark-thinking-step']".to_string(),
        ".steps-list .step-row".to_string(),
        ".step-row".to_string(),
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

fn default_thinking_complete_markers() -> Vec<String> {
    vec![
        "Complete".to_string(),
        "Completed".to_string(),
        "已完成".to_string(),
        "完成".to_string(),
    ]
}

// Assumption: GEMINI-A02 (see docs/ORCA_ASSUMPTIONS.md)
fn default_streaming_indicators() -> Vec<String> {
    vec![
        "section[data-test-id='model-response']:not([data-turn-status='settled']):not([data-turn-status='failed']):not([data-turn-status='error']):not([data-turn-status='cancelled']):not([data-turn-status='aborted'])".to_string(),
        "section[data-testid='model-response']:not([data-turn-status='settled']):not([data-turn-status='failed']):not([data-turn-status='error']):not([data-turn-status='cancelled']):not([data-turn-status='aborted'])".to_string(),
        "[data-turn-status='streaming']".to_string(),
        "[data-turn-status='pending']".to_string(),
        "[data-turn-status='generating']".to_string(),
        ".response-streaming".to_string(),
        "[data-is-streaming='true']".to_string(),
        ".avatar_spinner_animation".to_string(),
        "bard-avatar[is-loading='true']".to_string(),
        ".loading-spinner".to_string(),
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

fn default_reply_image_containers() -> Vec<String> {
    vec![
        "[data-testid='image-media-container']".to_string(),
        "[data-test-id='image-media-container']".to_string(),
        "[data-stream-block$='_Image']".to_string(),
        "[data-stream-block$='_ImageGenerationOutput']".to_string(),
        "[data-stream-block$='_Carousel']".to_string(),
        "generated-image".to_string(),
        "single-image".to_string(),
        "image-carousel".to_string(),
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
        "spark-thinking-steps".to_string(),
        ".spark-thinking-container".to_string(),
        "section[data-test-id='confirmation-action-card']".to_string(),
        "section[data-testid='confirmation-action-card']".to_string(),
        "[data-test-id='confirmation-action-card']".to_string(),
        "[data-testid='confirmation-action-card']".to_string(),
        "[data-test-id='gem-banner-description-slot']".to_string(),
        "[data-testid='gem-banner-description-slot']".to_string(),
        ".v2-body-content:has(.button-row)".to_string(),
        ".v2-body-content:has(.button-group)".to_string(),
        "[data-card-style='permission']".to_string(),
        "[data-card-style='draftApproval']".to_string(),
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
        "[data-test-id='gem-banner-description-slot']".to_string(),
        "[data-testid='gem-banner-description-slot']".to_string(),
        ".v2-body-content:has(.button-row)".to_string(),
        ".v2-body-content:has(.button-group)".to_string(),
        "[data-card-style='permission']".to_string(),
        "[data-card-style='draftApproval']".to_string(),
    ]
}

fn default_confirmation_buttons_rows() -> Vec<String> {
    vec![
        "[data-test-id='confirmation-buttons-row']".to_string(),
        "[data-testid='confirmation-buttons-row']".to_string(),
        ".button-row".to_string(),
        ".button-group".to_string(),
    ]
}

fn default_confirmation_confirm_buttons() -> Vec<String> {
    vec![
        "button[data-test-id^='confirmation-primary-button']".to_string(),
        "button[data-testid^='confirmation-primary-button']".to_string(),
    ]
}

fn default_confirmation_allow_always_buttons() -> Vec<String> {
    vec![
        "button[data-test-id*='always-allow']".to_string(),
        "button[data-testid*='always-allow']".to_string(),
        "button[data-test-id*='allow-always']".to_string(),
        "button[data-testid*='allow-always']".to_string(),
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
        "[data-test-id='confirmation-body-disclosure']".to_string(),
        "[data-testid='confirmation-body-disclosure']".to_string(),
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
        "Allow once".to_string(),
        "允许一次".to_string(),
        "Confirm".to_string(),
        "Approve".to_string(),
        "Allow".to_string(),
        "Continue".to_string(),
        "确认".to_string(),
        "允许".to_string(),
        "继续".to_string(),
    ]
}

fn default_confirmation_allow_always_labels() -> Vec<String> {
    vec![
        "Always allow".to_string(),
        "Allow always".to_string(),
        "始终允许".to_string(),
        "总是允许".to_string(),
    ]
}

fn default_confirmation_cancel_labels() -> Vec<String> {
    vec![
        "Don't allow".to_string(),
        "Do not allow".to_string(),
        "Deny".to_string(),
        "不允许".to_string(),
        "Cancel".to_string(),
        "Decline".to_string(),
        "Reject".to_string(),
        "取消".to_string(),
        "拒绝".to_string(),
    ]
}

fn default_sidebar_open_button() -> Vec<String> {
    vec![
        "button[data-test-id='side-nav-sparkle-button']".to_string(),
        "button[data-testid='side-nav-sparkle-button']".to_string(),
        "button[data-test-id='side-nav-menu-button']".to_string(),
        "button[data-testid='side-nav-menu-button']".to_string(),
        "button[aria-label*='Open sidebar' i]".to_string(),
        "button[aria-label*='Main menu' i]".to_string(),
        "button[aria-label*='展开']".to_string(),
        "button[aria-label*='菜单']".to_string(),
    ]
}

fn default_sidebar_containers() -> Vec<String> {
    vec![
        "bard-sidenav".to_string(),
        "side-navigation-v2".to_string(),
        "mat-sidenav".to_string(),
        ".conversation-items-container".to_string(),
        "bard-sidenav nav".to_string(),
        "side-navigation-v2 nav".to_string(),
        "nav".to_string(),
    ]
}

fn default_sidebar_scroll_containers() -> Vec<String> {
    vec![
        "bard-sidenav nav".to_string(),
        "side-navigation-v2 nav".to_string(),
        "bard-sidenav .overflow-container".to_string(),
        ".conversation-items-container".to_string(),
        "nav".to_string(),
    ]
}

fn default_sidebar_conversation_rows() -> Vec<String> {
    vec![
        "[data-test-id='conversation']".to_string(),
        "[data-testid='conversation']".to_string(),
        ".conversation-items-container > *".to_string(),
        "[role='listitem']".to_string(),
    ]
}

fn default_sidebar_actions_menu_button() -> Vec<String> {
    vec![
        "button[data-test-id='actions-menu-button']".to_string(),
        "button[data-testid='actions-menu-button']".to_string(),
        "button[aria-haspopup='menu']".to_string(),
    ]
}

fn default_sidebar_menu_panels() -> Vec<String> {
    vec![
        "[role='menu']".to_string(),
        ".mat-mdc-menu-panel".to_string(),
        ".cdk-overlay-pane [role='menu']".to_string(),
    ]
}

fn default_sidebar_delete_menu_items() -> Vec<String> {
    vec![
        "[data-test-id='delete-button']".to_string(),
        "[data-testid='delete-button']".to_string(),
        "button[data-test-id*='delete' i]".to_string(),
        "button[data-testid*='delete' i]".to_string(),
        "[role='menuitem'][data-test-id*='delete' i]".to_string(),
        "[role='menuitem'][data-testid*='delete' i]".to_string(),
    ]
}

fn default_sidebar_delete_icon_names() -> Vec<String> {
    vec![
        "delete".to_string(),
        "delete_outline".to_string(),
        "delete_forever".to_string(),
    ]
}

fn default_sidebar_delete_labels() -> Vec<String> {
    vec![
        "Delete".to_string(),
        "删除".to_string(),
        "刪除".to_string(),
        "削除".to_string(),
        "Supprimer".to_string(),
        "Löschen".to_string(),
        "Eliminar".to_string(),
    ]
}

fn default_sidebar_confirm_dialogs() -> Vec<String> {
    vec![
        "[role='dialog']".to_string(),
        "[role='alertdialog']".to_string(),
        "mat-dialog-container".to_string(),
    ]
}

fn default_sidebar_delete_confirm_buttons() -> Vec<String> {
    vec![
        "button[data-test-id='confirm-button']".to_string(),
        "button[data-testid='confirm-button']".to_string(),
        "button[data-test-id='delete-confirm-button']".to_string(),
        "button[data-testid='delete-confirm-button']".to_string(),
    ]
}

fn default_sidebar_delete_cancel_labels() -> Vec<String> {
    vec![
        "Cancel".to_string(),
        "取消".to_string(),
        "キャンセル".to_string(),
        "Annuler".to_string(),
        "Abbrechen".to_string(),
        "Cancelar".to_string(),
    ]
}

/// Signal category by which a sidebar menu item or confirm dialog button was matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMatchSignal {
    TestId,
    Icon,
    Label,
}

/// Pure helper mirroring the in-browser sidebar menu item classifier:
/// priority 1 = dedicated test ID, 2 = Material trash icon name, 3 = multi-language label.
pub fn classify_delete_menu_item(
    test_id: Option<&str>,
    icon_name: Option<&str>,
    label_or_aria: &str,
    cfg: &SelectorsConfig,
) -> Option<DeleteMatchSignal> {
    if let Some(tid) = test_id.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tid.to_ascii_lowercase();
        if lower == "delete-button" || lower.contains("delete") {
            return Some(DeleteMatchSignal::TestId);
        }
    }
    if let Some(icon) = icon_name.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = icon.to_ascii_lowercase();
        if cfg
            .sidebar_delete_icon_names
            .iter()
            .any(|cand| cand.trim().eq_ignore_ascii_case(&lower))
        {
            return Some(DeleteMatchSignal::Icon);
        }
    }
    let norm = label_or_aria.trim().to_lowercase();
    if !norm.is_empty()
        && cfg.sidebar_delete_labels.iter().any(|lbl| {
            let l = lbl.trim().to_lowercase();
            !l.is_empty() && (norm == l || norm.starts_with(&format!("{} ", l)))
        })
    {
        return Some(DeleteMatchSignal::Label);
    }
    None
}

/// Pure helper mirroring the in-browser confirmation dialog button classifier:
/// matches confirm test ID or multi-language Delete label while strictly excluding Cancel labels.
pub fn classify_delete_confirm_button(
    test_id: Option<&str>,
    label_or_aria: &str,
    cfg: &SelectorsConfig,
) -> Option<DeleteMatchSignal> {
    let norm = label_or_aria.trim().to_lowercase();
    if !norm.is_empty()
        && cfg.sidebar_delete_cancel_labels.iter().any(|c| {
            let cl = c.trim().to_lowercase();
            !cl.is_empty() && (norm == cl || norm.contains(&cl))
        })
    {
        return None;
    }
    if let Some(tid) = test_id.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tid.to_ascii_lowercase();
        if lower == "confirm-button" || lower == "delete-confirm-button" {
            return Some(DeleteMatchSignal::TestId);
        }
    }
    if !norm.is_empty()
        && cfg.sidebar_delete_labels.iter().any(|lbl| {
            let l = lbl.trim().to_lowercase();
            !l.is_empty() && (norm == l || norm.starts_with(&format!("{} ", l)))
        })
    {
        return Some(DeleteMatchSignal::Label);
    }
    None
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
    #[serde(default = "default_thinking_container")]
    pub thinking_container: Vec<String>,
    #[serde(default = "default_thinking_heading")]
    pub thinking_heading: Vec<String>,
    #[serde(default = "default_thinking_steps")]
    pub thinking_steps: Vec<String>,
    #[serde(default)]
    pub thinking_tool_badges: Vec<String>,
    #[serde(default = "default_thinking_complete_markers")]
    pub thinking_complete_markers: Vec<String>,
    #[serde(default)]
    pub response_containers: Vec<String>,
    #[serde(default = "default_reply_image_containers")]
    pub reply_image_containers: Vec<String>,
    #[serde(default = "default_response_exclude_selectors")]
    pub response_exclude_selectors: Vec<String>,
    #[serde(default = "default_streaming_indicators")]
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
    #[serde(default = "default_confirmation_allow_always_buttons")]
    pub confirmation_allow_always_buttons: Vec<String>,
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
    #[serde(default = "default_confirmation_allow_always_labels")]
    pub confirmation_allow_always_labels: Vec<String>,
    #[serde(default = "default_confirmation_cancel_labels")]
    pub confirmation_cancel_labels: Vec<String>,
    #[serde(default = "default_sidebar_open_button")]
    pub sidebar_open_button: Vec<String>,
    #[serde(default = "default_sidebar_containers")]
    pub sidebar_containers: Vec<String>,
    #[serde(default = "default_sidebar_scroll_containers")]
    pub sidebar_scroll_containers: Vec<String>,
    #[serde(default = "default_sidebar_conversation_rows")]
    pub sidebar_conversation_rows: Vec<String>,
    #[serde(default = "default_sidebar_actions_menu_button")]
    pub sidebar_actions_menu_button: Vec<String>,
    #[serde(default = "default_sidebar_menu_panels")]
    pub sidebar_menu_panels: Vec<String>,
    #[serde(default = "default_sidebar_delete_menu_items")]
    pub sidebar_delete_menu_items: Vec<String>,
    #[serde(default = "default_sidebar_delete_icon_names")]
    pub sidebar_delete_icon_names: Vec<String>,
    #[serde(default = "default_sidebar_delete_labels")]
    pub sidebar_delete_labels: Vec<String>,
    #[serde(default = "default_sidebar_confirm_dialogs")]
    pub sidebar_confirm_dialogs: Vec<String>,
    #[serde(default = "default_sidebar_delete_confirm_buttons")]
    pub sidebar_delete_confirm_buttons: Vec<String>,
    #[serde(default = "default_sidebar_delete_cancel_labels")]
    pub sidebar_delete_cancel_labels: Vec<String>,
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
