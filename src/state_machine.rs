use crate::config::DeliveryMode;
use crate::markdown::html_to_markdown;
use crate::selectors::SelectorsConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const DEFAULT_STABLE_POLLS: usize = 10;
pub const DEFAULT_UNCONFIRMED_SETTLE_POLLS: usize = 20;
pub const DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS: usize = 10;
pub const DEFAULT_EMPTY_GRACE_POLLS: usize = 25;
pub const DEFAULT_PENDING_MEDIA_GRACE_POLLS: usize = 60;
pub const DEFAULT_MAX_CONFIRMATION_PROMPTS: usize = 20;
pub const DEFAULT_POST_CONFIRM_GRACE_POLLS: usize = 25;
pub const DEFAULT_TURN_ERROR_CONFIRM_POLLS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Confirm,
    AllowAlways,
    Cancel,
    ShowChrome,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationCard {
    pub title: String,
    pub summary: String,
    pub confirm_label: String,
    pub cancel_label: String,
    /// Optional third button label for 3-button MCP permission cards (e.g. "始终允许" / "Always allow").
    #[serde(default)]
    pub allow_always_label: Option<String>,
    /// Stable fingerprint derived from normalized card title + summary + button labels.
    /// Combined with turn ID and card instance index in `ResponseCaptureMachine` so identical
    /// cards in consecutive turns or distinct instances within a turn are never swallowed.
    pub fingerprint: String,
    /// Optional DOM `data-test-id` / `data-testid` locator of the Confirm / Allow Once button.
    #[serde(default)]
    pub confirm_test_id: Option<String>,
    /// Optional DOM `data-test-id` / `data-testid` locator of the Cancel / Don't Allow button.
    #[serde(default)]
    pub cancel_test_id: Option<String>,
    /// Optional DOM `data-test-id` / `data-testid` locator of the Always Allow button.
    #[serde(default)]
    pub allow_always_test_id: Option<String>,
    /// Optional 0-based instance index of this confirmation card within its turn container.
    #[serde(default)]
    pub card_index: Option<usize>,
}

impl ConfirmationCard {
    pub fn new(
        title: impl Into<String>,
        summary: impl Into<String>,
        confirm_label: impl Into<String>,
        cancel_label: impl Into<String>,
        confirm_test_id: Option<String>,
        cancel_test_id: Option<String>,
    ) -> Self {
        let title = normalize_inline_space(&title.into());
        let summary = summary.into().trim().to_string();
        let confirm_label = normalize_inline_space(&confirm_label.into());
        let cancel_label = normalize_inline_space(&cancel_label.into());
        let fingerprint =
            compute_confirmation_fingerprint(&title, &summary, &confirm_label, &cancel_label);
        Self {
            title,
            summary,
            confirm_label,
            cancel_label,
            allow_always_label: None,
            fingerprint,
            confirm_test_id,
            cancel_test_id,
            allow_always_test_id: None,
            card_index: None,
        }
    }

    pub fn with_allow_always(
        mut self,
        allow_always_label: Option<String>,
        allow_always_test_id: Option<String>,
    ) -> Self {
        self.allow_always_label = allow_always_label
            .map(|s| normalize_inline_space(&s))
            .filter(|s| !s.is_empty());
        self.allow_always_test_id = allow_always_test_id.filter(|s| !s.trim().is_empty());
        self
    }

    pub fn with_card_index(mut self, index: Option<usize>) -> Self {
        self.card_index = index;
        self
    }
}

pub fn compute_confirmation_fingerprint(
    title: &str,
    summary: &str,
    confirm_label: &str,
    cancel_label: &str,
) -> String {
    // Deterministic FNV-1a 64-bit hash over normalized fields (no external crate needed)
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let canonical = format!(
        "{}|{}|{}|{}",
        norm(title),
        norm(summary),
        norm(confirm_label),
        norm(cancel_label)
    );
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("card-{:016x}", hash)
}

/// Strictly match a button's visible text against configured confirm/cancel labels.
/// Prevents false positives on long prose buttons or unrelated follow-up chips (e.g. "Yes").
pub fn matches_confirmation_label(button_text: &str, labels: &[String]) -> bool {
    let cleaned = normalize_inline_space(button_text);
    if cleaned.is_empty() || cleaned.chars().count() > 32 {
        return false;
    }
    let lower = cleaned.to_lowercase();
    for raw_label in labels {
        let label = normalize_inline_space(raw_label).to_lowercase();
        if label.is_empty() {
            continue;
        }
        if lower == label {
            return true;
        }
        // Allow short prefixed labels like "Confirm edits" or "确认执行",
        // requiring a word boundary for ASCII labels so e.g. "allow" does not match "swallow".
        if label.is_ascii() {
            if let Some(rest) = lower.strip_prefix(&label) {
                if rest.starts_with(' ') || rest.starts_with('(') || rest.starts_with('-') {
                    return true;
                }
            }
        } else if lower.starts_with(&label) && cleaned.chars().count() <= 12 {
            return true;
        }
    }
    false
}

/// Pure-Rust HTML confirmation-card detector calibrated against Gemini Web's real
/// `section[data-test-id='confirmation-action-card']` DOM (as well as generic card fallbacks).
/// Mirrors the strict rules enforced in browser JS:
/// - Ignores excluded containers (`[data-testid='elicitation']`, FollowUp chips, action bars);
/// - Requires BOTH a visible enabled confirm-like button AND a visible enabled cancel-like button
///   inside the same card/action container;
/// - Rejects disabled (`disabled` / `aria-disabled="true"`) or hidden buttons.
pub fn detect_confirmation_card_from_html(
    turn_html: &str,
    selectors: &SelectorsConfig,
) -> Option<ConfirmationCard> {
    if turn_html.trim().is_empty() {
        return None;
    }

    // Remove excluded containers (follow-up elicitation chips, response action bars, thinking steps)
    let cleaned_turn = strip_excluded_html_blocks(turn_html);

    // Pass 1: Explicit confirmation card containers (`data-test-id="confirmation-action-card"`,
    // `data-testid="confirmation-action-card"`, `data-card-style="permission"`, `data-card-style="draftApproval"`).
    let explicit_cards = extract_tagged_blocks_matching(&cleaned_turn, |open_tag| {
        let lower = open_tag.to_ascii_lowercase();
        lower.contains("confirmation-action-card")
            || lower.contains("data-card-style=\"permission\"")
            || lower.contains("data-card-style='permission'")
            || lower.contains("data-card-style=\"draftapproval\"")
            || lower.contains("data-card-style='draftapproval'")
    });

    for (idx, card_html) in explicit_cards.into_iter().enumerate().rev() {
        if let Some(card) = extract_card_from_container_html(&card_html, selectors, true) {
            return Some(card.with_card_index(Some(idx)));
        }
    }

    // Pass 2: Generic card container fallback (`<section>`, `role="dialog"`, `role="region"`),
    // checked before bare button rows so we preserve the card heading and body!
    let generic_cards = extract_tagged_blocks_matching(&cleaned_turn, |open_tag| {
        let lower = open_tag.to_ascii_lowercase();
        lower.starts_with("<section")
            || lower.contains("role=\"dialog\"")
            || lower.contains("role='dialog'")
            || lower.contains("role=\"region\"")
            || lower.contains("role='region'")
    });

    for (idx, container_html) in generic_cards.into_iter().enumerate().rev() {
        if let Some(card) = extract_card_from_container_html(&container_html, selectors, false) {
            return Some(card.with_card_index(Some(idx)));
        }
    }

    // Pass 3: Bare `confirmation-buttons-row` fallback if not wrapped in a semantic card element
    let button_rows = extract_tagged_blocks_matching(&cleaned_turn, |open_tag| {
        open_tag.to_ascii_lowercase().contains("confirmation-buttons-row")
    });

    for (idx, row_html) in button_rows.into_iter().enumerate().rev() {
        if let Some(card) = extract_card_from_container_html(&row_html, selectors, false) {
            return Some(card.with_card_index(Some(idx)));
        }
    }

    None
}

#[derive(Debug, Clone)]
struct ParsedButton {
    text: String,
    test_id: Option<String>,
    enabled: bool,
    visible: bool,
}

fn extract_card_from_container_html(
    container_html: &str,
    selectors: &SelectorsConfig,
    is_explicit_card: bool,
) -> Option<ConfirmationCard> {
    let buttons = parse_html_buttons(container_html);
    if buttons.len() < 2 {
        return None;
    }

    let mut confirm_btn: Option<&ParsedButton> = None;
    let mut allow_always_btn: Option<&ParsedButton> = None;
    let mut cancel_btn: Option<&ParsedButton> = None;

    for btn in &buttons {
        if !btn.enabled || !btn.visible {
            continue;
        }
        let tid_lower = btn
            .test_id
            .as_deref()
            .map(|id| id.to_ascii_lowercase())
            .unwrap_or_default();
        let is_primary_testid = tid_lower.starts_with("confirmation-primary-button");
        let is_secondary_testid = tid_lower.starts_with("confirmation-secondary-button");
        let is_allow_always_testid =
            tid_lower.contains("always-allow") || tid_lower.contains("allow-always");

        // Strict priority order:
        // 1. Cancel labels FIRST (so "不允许" / "Don't allow" never false-match confirm)
        // 2. Allow-Always labels / test-id SECOND (so "Allow always" / "始终允许" never false-match "Allow" or primary-button confirm)
        // 3. Confirm / Allow-Once labels THIRD ("允许一次" / "Allow once" / "Confirm")
        // 4. Explicit-card primary/secondary test-id fallback ONLY when label did not match any known set
        let is_cancel_label =
            matches_confirmation_label(&btn.text, &selectors.confirmation_cancel_labels);
        let is_allow_always_label =
            matches_confirmation_label(&btn.text, &selectors.confirmation_allow_always_labels);
        let is_confirm_label =
            matches_confirmation_label(&btn.text, &selectors.confirmation_confirm_labels);

        if is_cancel_label {
            if cancel_btn.is_none() {
                cancel_btn = Some(btn);
            }
        } else if is_allow_always_label || (is_explicit_card && is_allow_always_testid) {
            if allow_always_btn.is_none() {
                allow_always_btn = Some(btn);
            }
        } else if is_confirm_label {
            if confirm_btn.is_none() {
                confirm_btn = Some(btn);
            }
        } else if is_explicit_card {
            if is_primary_testid && confirm_btn.is_none() {
                confirm_btn = Some(btn);
            } else if is_secondary_testid && cancel_btn.is_none() {
                cancel_btn = Some(btn);
            }
        }
    }

    let (confirm, cancel) = match (confirm_btn, cancel_btn) {
        (Some(c), Some(x)) => (c, x),
        _ => return None,
    };

    let title = extract_first_heading_text(container_html)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Gemini Web Confirmation".to_string());

    let summary = extract_confirmation_body_text(container_html, &title)
        .unwrap_or_default()
        .trim()
        .to_string();

    Some(
        ConfirmationCard::new(
            title,
            summary,
            confirm.text.clone(),
            cancel.text.clone(),
            confirm.test_id.clone(),
            cancel.test_id.clone(),
        )
        .with_allow_always(
            allow_always_btn.map(|b| b.text.clone()),
            allow_always_btn.and_then(|b| b.test_id.clone()),
        ),
    )
}

/// Strip Gemini Web confirmation action card subtrees from Phase 2 response HTML
/// so interactive/historical permission cards never leak into assistant Markdown.
pub fn strip_confirmation_card_html(html: &str) -> String {
    let mut out = html.to_string();
    loop {
        let mut removed = false;
        let bytes = out.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
                if let Some(gt_rel) = out[i..].find('>') {
                    let open_tag = &out[i..=i + gt_rel];
                    if is_confirmation_card_open_tag(open_tag) {
                        if let Some((end_idx, _)) = find_matching_element_end(&out, i) {
                            out.replace_range(i..end_idx, "");
                            removed = true;
                            break;
                        }
                    }
                    i += gt_rel + 1;
                    continue;
                }
            }
            i += 1;
        }
        if !removed {
            break;
        }
    }
    out
}

fn is_confirmation_card_open_tag(open_tag: &str) -> bool {
    let lower_tag = open_tag.to_ascii_lowercase();
    lower_tag.contains("data-test-id=\"confirmation-action-card\"")
        || lower_tag.contains("data-test-id='confirmation-action-card'")
        || lower_tag.contains("data-testid=\"confirmation-action-card\"")
        || lower_tag.contains("data-testid='confirmation-action-card'")
        || lower_tag.contains("data-card-style=\"permission\"")
        || lower_tag.contains("data-card-style='permission'")
        || lower_tag.contains("data-card-style=\"draftapproval\"")
        || lower_tag.contains("data-card-style='draftapproval'")
        || lower_tag.contains("data-test-id=\"confirmation-buttons-row\"")
        || lower_tag.contains("data-test-id='confirmation-buttons-row'")
        || lower_tag.contains("data-testid=\"confirmation-buttons-row\"")
        || lower_tag.contains("data-testid='confirmation-buttons-row'")
}

fn strip_excluded_html_blocks(html: &str) -> String {
    let mut out = html.to_string();
    loop {
        let mut removed = false;
        let bytes = out.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
                if let Some(gt_rel) = out[i..].find('>') {
                    let open_tag = &out[i..=i + gt_rel];
                    let lower_tag = open_tag.to_ascii_lowercase();
                    let is_excluded = lower_tag.contains("data-testid=\"elicitation\"")
                        || lower_tag.contains("data-testid='elicitation'")
                        || lower_tag.contains("data-test-id=\"elicitation\"")
                        || lower_tag.contains("data-test-id='elicitation'")
                        || lower_tag.contains("data-testid=\"chat-response-action-bar\"")
                        || lower_tag.contains("data-testid='chat-response-action-bar'")
                        || lower_tag.contains("data-test-id=\"chat-response-action-bar\"")
                        || lower_tag.contains("data-test-id='chat-response-action-bar'")
                        || lower_tag.starts_with("<message-actions")
                        || extract_attr(open_tag, "data-stream-block")
                            .map(|v| v.to_ascii_lowercase().contains("followup"))
                            .unwrap_or(false);
                    if is_excluded {
                        if let Some((end_idx, _)) = find_matching_element_end(&out, i) {
                            out.replace_range(i..end_idx, "");
                            removed = true;
                            break;
                        }
                    }
                    i += gt_rel + 1;
                    continue;
                }
            }
            i += 1;
        }
        if !removed {
            break;
        }
    }
    out
}

fn extract_tagged_blocks_matching<F>(html: &str, pred: F) -> Vec<String>
where
    F: Fn(&str) -> bool,
{
    let mut results = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
            if let Some(gt_rel) = html[i..].find('>') {
                let open_tag = &html[i..=i + gt_rel];
                if pred(open_tag) {
                    if let Some((end_idx, _)) = find_matching_element_end(html, i) {
                        results.push(html[i..end_idx].to_string());
                    }
                }
                i += gt_rel + 1;
                continue;
            }
        }
        i += 1;
    }
    results
}

fn find_matching_element_end(html: &str, start: usize) -> Option<(usize, String)> {
    let rest = &html[start..];
    if !rest.starts_with('<') {
        return None;
    }
    let gt = rest.find('>')?;
    let open_inner = &rest[1..gt];
    let tag_name = open_inner
        .split_whitespace()
        .next()?
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if tag_name.is_empty() {
        return None;
    }
    if open_inner.trim_end().ends_with('/') {
        return Some((start + gt + 1, tag_name));
    }

    let mut depth = 1usize;
    let mut cursor = start + gt + 1;
    let lower = html.to_ascii_lowercase();
    while cursor < html.len() {
        let next_lt = match lower[cursor..].find('<') {
            Some(rel) => cursor + rel,
            None => return Some((html.len(), tag_name)),
        };
        let next_gt = match lower[next_lt..].find('>') {
            Some(rel) => next_lt + rel,
            None => return Some((html.len(), tag_name)),
        };
        let tag_content = lower[next_lt + 1..next_gt].trim();
        if let Some(closing) = tag_content.strip_prefix('/') {
            let close_name = closing.split_whitespace().next().unwrap_or("");
            if close_name == tag_name {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((next_gt + 1, tag_name));
                }
            }
        } else if !tag_content.starts_with('!')
            && !tag_content.ends_with('/')
            && tag_content
                .split_whitespace()
                .next()
                .map(|n| n == tag_name)
                .unwrap_or(false)
        {
            depth += 1;
        }
        cursor = next_gt + 1;
    }
    Some((html.len(), tag_name))
}

fn parse_html_buttons(html: &str) -> Vec<ParsedButton> {
    let mut buttons = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find("<button") {
        let start = cursor + rel;
        let after = lower.as_bytes().get(start + 7).copied();
        if !matches!(after, Some(b' ') | Some(b'>') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            cursor = start + 7;
            continue;
        }
        let open_end = match html[start..].find('>') {
            Some(r) => start + r,
            None => break,
        };
        let (end_idx, _) = match find_matching_element_end(html, start) {
            Some(v) => v,
            None => break,
        };
        let open_tag = &html[start..=open_end];
        let inner_end = end_idx.saturating_sub("</button>".len()).max(open_end + 1);
        let inner_html = &html[open_end + 1..inner_end];

        let test_id = extract_attr(open_tag, "data-test-id")
            .or_else(|| extract_attr(open_tag, "data-testid"));
        let enabled = !is_button_disabled_tag(open_tag);
        let visible = !is_hidden_tag(open_tag);
        let text = clean_inner_html_text(inner_html);

        buttons.push(ParsedButton {
            text,
            test_id,
            enabled,
            visible,
        });
        cursor = end_idx;
    }
    buttons
}

fn is_button_disabled_tag(open_tag: &str) -> bool {
    let lower = open_tag.to_ascii_lowercase();
    if let Some(aria) = extract_attr(&lower, "aria-disabled") {
        if aria.trim() == "true" {
            return true;
        }
    }
    if let Some(data_dis) = extract_attr(&lower, "data-disabled") {
        if data_dis.trim() == "true" || data_dis.trim().is_empty() {
            return true;
        }
    }
    // Match standalone `disabled` boolean attribute (not `aria-disabled` or `data-disabled`)
    for token in lower
        .trim_start_matches('<')
        .trim_end_matches('>')
        .split_whitespace()
        .skip(1)
    {
        if token == "disabled"
            || token.starts_with("disabled=")
                && !matches!(
                    token.trim_start_matches("disabled=").trim_matches(['"', '\'']),
                    "false"
                )
        {
            return true;
        }
    }
    false
}

fn is_hidden_tag(open_tag: &str) -> bool {
    let lower = open_tag.to_ascii_lowercase();
    if lower.contains("display:none")
        || lower.contains("display: none")
        || lower.contains("visibility:hidden")
        || lower.contains("visibility: hidden")
        || lower.contains("opacity:0")
        || lower.contains("opacity: 0")
    {
        return true;
    }
    for token in lower
        .trim_start_matches('<')
        .trim_end_matches('>')
        .split_whitespace()
        .skip(1)
    {
        if token == "hidden" || token.starts_with("hidden=") {
            return true;
        }
    }
    false
}

fn extract_attr(open_tag: &str, attr_name: &str) -> Option<String> {
    let lower = open_tag.to_ascii_lowercase();
    let needle_dq = format!("{}=\"", attr_name.to_ascii_lowercase());
    if let Some(pos) = lower.find(&needle_dq) {
        let val_start = pos + needle_dq.len();
        if let Some(end_rel) = open_tag[val_start..].find('"') {
            return Some(open_tag[val_start..val_start + end_rel].to_string());
        }
    }
    let needle_sq = format!("{}='", attr_name.to_ascii_lowercase());
    if let Some(pos) = lower.find(&needle_sq) {
        let val_start = pos + needle_sq.len();
        if let Some(end_rel) = open_tag[val_start..].find('\'') {
            return Some(open_tag[val_start..val_start + end_rel].to_string());
        }
    }
    None
}

fn strip_aria_hidden_and_icons(html: &str) -> String {
    let mut cleaned = html.to_string();
    loop {
        let lower = cleaned.to_ascii_lowercase();
        let mut removed = false;
        for marker in ["aria-hidden=\"true\"", "aria-hidden='true'", "<svg", "<mat-icon"] {
            if let Some(pos) = lower.find(marker) {
                if let Some(tag_start) = lower[..pos].rfind('<') {
                    if let Some((end_idx, _)) = find_matching_element_end(&cleaned, tag_start) {
                        cleaned.replace_range(tag_start..end_idx, " ");
                        removed = true;
                        break;
                    }
                }
            }
        }
        if !removed {
            break;
        }
    }
    cleaned
}

fn clean_inner_html_text(inner_html: &str) -> String {
    // Strip aria-hidden="true" spans/icons and svg blocks before converting to text
    let cleaned = strip_aria_hidden_and_icons(inner_html);
    normalize_inline_space(&html_to_markdown(&cleaned))
}

fn extract_first_heading_text(html: &str) -> Option<String> {
    for tag in ["<h3", "<h2", "<h4"] {
        let lower = html.to_ascii_lowercase();
        if let Some(start) = lower.find(tag) {
            if let Some((end_idx, _)) = find_matching_element_end(html, start) {
                let text = normalize_inline_space(&html_to_markdown(&html[start..end_idx]))
                    .trim_start_matches('#')
                    .trim()
                    .to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

fn extract_confirmation_body_text(container_html: &str, title: &str) -> Option<String> {
    // Prefer explicit `data-test-id="confirmation-body"` or `data-test-id="confirmation-body-disclosure"`
    let body_blocks = extract_tagged_blocks_matching(container_html, |open_tag| {
        let lower = open_tag.to_ascii_lowercase();
        lower.contains("confirmation-body")
    });
    if let Some(body_html) = body_blocks.first() {
        let sanitized = strip_aria_hidden_and_icons(body_html);
        let md = html_to_markdown(&sanitized).trim().to_string();
        if !md.is_empty() {
            return Some(md);
        }
    }

    // Fallback: remove button rows and heading, then render remaining body text
    let mut fallback = container_html.to_string();
    loop {
        let lower = fallback.to_ascii_lowercase();
        if let Some(pos) = lower.find("<button") {
            if let Some((end_idx, _)) = find_matching_element_end(&fallback, pos) {
                fallback.replace_range(pos..end_idx, "");
                continue;
            }
        }
        break;
    }
    let md = html_to_markdown(&fallback);
    let cleaned = md
        .lines()
        .map(|l| l.trim())
        .filter(|l| {
            !l.is_empty()
                && l.trim_start_matches('#').trim() != title.trim()
        })
        .collect::<Vec<_>>()
        .join("\n");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn normalize_inline_space(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplyImageDescriptor {
    pub src: String,
    pub alt: String,
    pub is_generated: bool,
    pub complete: bool,
    pub natural_width: u32,
    pub natural_height: u32,
}

#[derive(Debug, Clone, Default)]
pub struct DomSnapshot {
    pub url: String,
    pub auth_blocked: Option<String>,
    pub is_generating: bool,
    /// Positive completion confirmation from the DOM (e.g. response action bar visible
    /// and `data-turn-status="settled"`). `None` means unknown/legacy snapshot;
    /// `Some(false)` requires an extended stability window to prevent mid-table cutoff.
    pub completion_confirmed: Option<bool>,
    /// Stable identifier of the latest model-response turn container (used to detect
    /// if Gemini Web opens a fresh response section after clicking Confirm).
    pub turn_id: Option<String>,
    pub thought_heading: Option<String>,
    /// Ordered timeline items (thought step lines and tool connector badges).
    pub thought_items: Vec<String>,
    pub thought_complete: bool,
    /// Raw HTML of the latest model response container (fallback when blocks are not provided).
    pub response_html: String,
    /// Ordered top-level block HTML snippets inside the latest response body container.
    /// Used for Safe Block-Boundary Streaming (Plan A).
    pub response_blocks_html: Vec<String>,
    /// Parallel to `response_blocks_html`: `true` if block `i` contains an image container
    /// whose `<img>` has not yet materialized or finished loading (`!complete || naturalWidth == 0`).
    pub response_blocks_pending_media: Vec<bool>,
    /// True if any reply image container in the current turn is still loading/materializing.
    pub has_pending_media: bool,
    /// Structured descriptors of reply `<img>` elements detected in the latest model response.
    pub reply_images: Vec<ReplyImageDescriptor>,
    /// Active interactive confirmation card (`[ Cancel ] [ Confirm ]`) detected inside
    /// the latest model response turn, if visible and enabled.
    pub active_confirmation_card: Option<ConfirmationCard>,
    /// Terminal inline error reported on the latest model response turn (e.g.
    /// `data-turn-status="failed"` or `[data-testid="response-failure-inline-card"]`
    /// such as "Can't reach Gemini.").
    pub turn_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    ThoughtChunk(String),
    MessageChunk(String),
    MediaAttachment {
        id: String,
        title: String,
        mime_type: String,
        base64_data: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Continue(Vec<CaptureEvent>),
    ConfirmationRequired {
        events: Vec<CaptureEvent>,
        card: ConfirmationCard,
    },
    Done {
        events: Vec<CaptureEvent>,
        full_markdown: String,
        thoughts: Vec<String>,
    },
    Failed(String),
    AuthRequired(String),
}

#[derive(Debug, Clone)]
pub struct ResponseCaptureMachine {
    delivery_mode: DeliveryMode,
    stable_polls_required: usize,
    unconfirmed_settle_polls: usize,
    empty_grace_polls: usize,
    pending_media_grace_polls: usize,
    pending_media_wait_polls: usize,
    max_confirmation_prompts: usize,
    post_confirm_grace_polls: usize,
    seen_headings: HashSet<String>,
    emitted_timeline_keys: Vec<String>,
    emitted_thoughts: Vec<String>,
    emitted_heading: Option<String>,
    emitted_complete: bool,
    /// Set once any non-empty `CaptureEvent::MessageChunk` has been emitted in the
    /// current response phase. Suppresses late/trailing `ThoughtChunk` emissions so
    /// Orca never splits an in-progress assistant reply with a mid-reply divider.
    /// Reset on `begin_post_confirmation_wait()` and `roll_over_to_new_turn()`.
    answer_streaming_started: bool,
    /// Block-boundary streaming state (Plan A)
    emitted_block_count: usize,
    emitted_blocks_snapshot: Vec<String>,
    latest_blocks_md: Vec<String>,
    using_block_mode: bool,
    /// Legacy full-HTML prefix streaming fallback state
    emitted_markdown: String,
    latest_markdown: String,
    /// Accumulated markdown from prior response section(s) if Gemini Web opens a new
    /// turn container after clicking Confirm.
    accumulated_prefix_markdown: String,
    active_turn_id: Option<String>,
    last_observed_signature: Option<(Vec<String>, String)>,
    stable_poll_count: usize,
    seen_activity: bool,
    /// Set when at least one oversized animated image was emitted as an ACP `tool_call`
    /// attachment during this turn (so attachment-only turns settle cleanly).
    emitted_media_attachment: bool,
    /// Confirmation card loop guard & stability state
    prompted_card_fingerprints: HashSet<String>,
    prompted_card_count: usize,
    pending_card_signature: Option<(String, String)>,
    pending_card_stable_polls: usize,
    /// Post-confirmation continuation state
    post_confirm_waiting_for_change: bool,
    post_confirm_baseline_markdown: String,
    post_confirm_baseline_thoughts: Vec<String>,
    post_confirm_baseline_turn_id: Option<String>,
    post_confirm_active: bool,
    /// Fail-fast consecutive poll tracking for terminal Gemini Web inline errors
    pending_turn_error: Option<String>,
    pending_turn_error_polls: usize,
}

impl ResponseCaptureMachine {
    pub fn new(delivery_mode: DeliveryMode) -> Self {
        Self::with_stable_polls(delivery_mode, DEFAULT_STABLE_POLLS)
    }

    pub fn with_stable_polls(delivery_mode: DeliveryMode, stable_polls_required: usize) -> Self {
        Self {
            delivery_mode,
            stable_polls_required: stable_polls_required.max(1),
            unconfirmed_settle_polls: DEFAULT_UNCONFIRMED_SETTLE_POLLS,
            empty_grace_polls: DEFAULT_EMPTY_GRACE_POLLS,
            pending_media_grace_polls: DEFAULT_PENDING_MEDIA_GRACE_POLLS,
            pending_media_wait_polls: 0,
            max_confirmation_prompts: DEFAULT_MAX_CONFIRMATION_PROMPTS,
            post_confirm_grace_polls: DEFAULT_POST_CONFIRM_GRACE_POLLS,
            seen_headings: HashSet::new(),
            emitted_timeline_keys: Vec::new(),
            emitted_thoughts: Vec::new(),
            emitted_heading: None,
            emitted_complete: false,
            answer_streaming_started: false,
            emitted_block_count: 0,
            emitted_blocks_snapshot: Vec::new(),
            latest_blocks_md: Vec::new(),
            using_block_mode: false,
            emitted_markdown: String::new(),
            latest_markdown: String::new(),
            accumulated_prefix_markdown: String::new(),
            active_turn_id: None,
            last_observed_signature: None,
            stable_poll_count: 0,
            seen_activity: false,
            emitted_media_attachment: false,
            prompted_card_fingerprints: HashSet::new(),
            prompted_card_count: 0,
            pending_card_signature: None,
            pending_card_stable_polls: 0,
            post_confirm_waiting_for_change: false,
            post_confirm_baseline_markdown: String::new(),
            post_confirm_baseline_thoughts: Vec::new(),
            post_confirm_baseline_turn_id: None,
            post_confirm_active: false,
            pending_turn_error: None,
            pending_turn_error_polls: 0,
        }
    }

    pub fn with_max_confirmation_prompts(mut self, max_prompts: usize) -> Self {
        self.max_confirmation_prompts = max_prompts;
        self
    }

    pub fn with_post_confirm_grace_polls(mut self, grace_polls: usize) -> Self {
        self.post_confirm_grace_polls = grace_polls.max(1);
        self
    }

    pub fn with_pending_media_grace_polls(mut self, grace_polls: usize) -> Self {
        self.pending_media_grace_polls = grace_polls.max(1);
        self
    }

    pub fn emitted_thoughts(&self) -> &[String] {
        &self.emitted_thoughts
    }

    pub fn latest_markdown(&self) -> &str {
        &self.latest_markdown
    }

    pub fn full_markdown(&self) -> String {
        if self.accumulated_prefix_markdown.is_empty() {
            self.latest_markdown.clone()
        } else if self.latest_markdown.is_empty() {
            self.accumulated_prefix_markdown.clone()
        } else {
            format!(
                "{}\n\n{}",
                self.accumulated_prefix_markdown, self.latest_markdown
            )
        }
    }

    pub fn prompted_card_count(&self) -> usize {
        self.prompted_card_count
    }

    /// Record that an oversized animated image was delivered as an ACP `tool_call`
    /// attachment so attachment-only turns are treated as having meaningful output.
    pub fn record_media_attachment_emitted(&mut self) {
        self.seen_activity = true;
        self.emitted_media_attachment = true;
    }

    /// Call after clicking Confirm on a confirmation card so the state machine
    /// waits for Gemini Web to resume generating / emit post-confirmation output
    /// instead of settling prematurely on the pre-click DOM snapshot.
    pub fn begin_post_confirmation_wait(&mut self) {
        self.post_confirm_waiting_for_change = true;
        self.post_confirm_active = true;
        self.post_confirm_baseline_markdown = self.latest_markdown.clone();
        self.post_confirm_baseline_thoughts = self.emitted_thoughts.clone();
        self.post_confirm_baseline_turn_id = self.active_turn_id.clone();
        self.answer_streaming_started = false;
        self.pending_media_wait_polls = 0;
        self.stable_poll_count = 0;
        self.last_observed_signature = None;
        self.pending_turn_error = None;
        self.pending_turn_error_polls = 0;
    }

    pub fn step(&mut self, snapshot: &DomSnapshot) -> StepOutcome {
        if let Some(reason) = &snapshot.auth_blocked {
            return StepOutcome::AuthRequired(reason.clone());
        }

        // Fail-fast on terminal Gemini Web inline errors (e.g. "Can't reach Gemini.").
        // Require consecutive non-generating polls so a transient DOM glitch cannot false-trigger.
        // Assumption: GEMINI-A02 (see docs/ORCA_ASSUMPTIONS.md)
        if let Some(raw_err) = snapshot
            .turn_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !snapshot.is_generating {
                if self.pending_turn_error.as_deref() == Some(raw_err) {
                    self.pending_turn_error_polls += 1;
                } else {
                    self.pending_turn_error = Some(raw_err.to_string());
                    self.pending_turn_error_polls = 1;
                }
                if self.pending_turn_error_polls >= DEFAULT_TURN_ERROR_CONFIRM_POLLS {
                    return StepOutcome::Failed(raw_err.to_string());
                }
                return StepOutcome::Continue(Vec::new());
            } else {
                self.pending_turn_error = None;
                self.pending_turn_error_polls = 0;
            }
        } else {
            self.pending_turn_error = None;
            self.pending_turn_error_polls = 0;
        }

        // Detect if Gemini Web opened a brand-new response turn container after confirmation
        if let Some(new_tid) = snapshot.turn_id.as_deref().filter(|s| !s.is_empty()) {
            match self.active_turn_id.as_deref() {
                None => {
                    self.active_turn_id = Some(new_tid.to_string());
                }
                Some(prev_tid) if prev_tid != new_tid && self.post_confirm_active => {
                    self.roll_over_to_new_turn(new_tid);
                }
                _ => {}
            }
        }

        let mut events = Vec::new();

        // If Gemini entered a fresh post-confirm thinking cycle where `thought_complete`
        // cleared back to false, allow the new cycle's completion marker to emit cleanly
        // before the post-confirm answer begins streaming.
        if self.post_confirm_active && !snapshot.thought_complete && self.emitted_complete {
            self.emitted_complete = false;
        }

        // Phase 1: Thinking / hidden tool timeline
        // Once real answer Markdown has started streaming in the current response phase
        // (`self.answer_streaming_started`), suppress late/trailing `ThoughtChunk`
        // emissions so Orca never splits an in-progress assistant reply with a mid-reply divider.
        if let Some(heading) = &snapshot.thought_heading {
            let trimmed = heading.trim();
            if !trimmed.is_empty() && self.emitted_heading.as_deref() != Some(trimmed) {
                self.emitted_heading = Some(trimmed.to_string());
                let key = normalize_thought_key(trimmed);
                if self.seen_headings.insert(key) && !self.answer_streaming_started {
                    let line = format!("{}\n", trimmed);
                    self.emitted_thoughts.push(trimmed.to_string());
                    events.push(CaptureEvent::ThoughtChunk(line));
                    self.seen_activity = true;
                }
            }
        }

        let incoming_items: Vec<(&str, String)> = snapshot
            .thought_items
            .iter()
            .filter_map(|item| {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some((trimmed, normalize_thought_key(trimmed)))
                }
            })
            .collect();

        for (trimmed, key) in diff_new_timeline_items(&self.emitted_timeline_keys, &incoming_items)
        {
            if is_complete_thought_marker(&key) {
                if !self.emitted_complete {
                    self.emitted_complete = true;
                    self.emitted_timeline_keys.push(key.clone());
                    if !self.answer_streaming_started {
                        self.emitted_thoughts.push("Complete".to_string());
                        events.push(CaptureEvent::ThoughtChunk("Complete\n".to_string()));
                        self.seen_activity = true;
                    }
                }
                continue;
            }
            self.emitted_timeline_keys.push(key.clone());
            if !self.answer_streaming_started {
                self.emitted_thoughts.push((*trimmed).to_string());
                events.push(CaptureEvent::ThoughtChunk(format!("{}\n", trimmed)));
                self.seen_activity = true;
            }
        }

        if snapshot.thought_complete && !self.emitted_complete {
            self.emitted_complete = true;
            if !self.answer_streaming_started {
                self.emitted_thoughts.push("Complete".to_string());
                events.push(CaptureEvent::ThoughtChunk("Complete\n".to_string()));
                self.seen_activity = true;
            }
        }

        // Phase 2: Answer generation
        let mut any_block_pending_media = false;
        let mut first_pending_non_empty_idx: Option<usize> = None;

        if !snapshot.response_blocks_html.is_empty() {
            self.using_block_mode = true;
            let mut kept_blocks: Vec<(String, bool)> =
                Vec::with_capacity(snapshot.response_blocks_html.len());
            for (idx, raw_html) in snapshot.response_blocks_html.iter().enumerate() {
                let pending = snapshot
                    .response_blocks_pending_media
                    .get(idx)
                    .copied()
                    .unwrap_or(false);
                if pending {
                    any_block_pending_media = true;
                }
                let cleaned = strip_confirmation_card_html(raw_html);
                let md = html_to_markdown(&cleaned);
                if !md.is_empty() || pending {
                    kept_blocks.push((md, pending));
                }
            }

            let first_pending_kept_idx = kept_blocks.iter().position(|(_, p)| *p);
            if let Some(p_idx) = first_pending_kept_idx {
                let non_empty_before = kept_blocks[..p_idx]
                    .iter()
                    .filter(|(m, _)| !m.is_empty())
                    .count();
                first_pending_non_empty_idx = Some(non_empty_before);
            }

            let blocks_md: Vec<String> = kept_blocks
                .iter()
                .filter_map(|(m, _)| if m.is_empty() { None } else { Some(m.clone()) })
                .collect();

            if !blocks_md.is_empty() || any_block_pending_media {
                self.seen_activity = true;
            }

            if !blocks_md.is_empty() {
                // Handle post-confirmation in-place card block replacement (even if block count also grew)
                if self.post_confirm_active && !self.emitted_blocks_snapshot.is_empty() {
                    let common = self
                        .emitted_blocks_snapshot
                        .iter()
                        .zip(blocks_md.iter())
                        .take_while(|(a, b)| a == b)
                        .count();
                    if common < blocks_md.len() && common < self.emitted_block_count {
                        // Only rebase if the replaced block is genuinely new post-confirm content
                        let old_blk = &self.emitted_blocks_snapshot[common];
                        let new_blk = &blocks_md[common];
                        if !new_blk.starts_with(old_blk) {
                            self.emitted_block_count = common;
                            self.emitted_blocks_snapshot.truncate(common);
                        }
                    }
                }

                self.latest_blocks_md = blocks_md;
                self.latest_markdown = self.latest_blocks_md.join("\n\n");

                // Safe Block-Boundary Streaming (Plan A) with pending-media hold:
                // While generating, ONLY emit finalized/sealed blocks [0 .. N-1] strictly
                // before the first block with pending/unloaded media. Keep the actively-growing
                // last block AND any pending-media block (plus blocks after it) buffered so
                // async images materialize in exact DOM order.
                if self.delivery_mode == DeliveryMode::Stream && snapshot.is_generating {
                    let base_sealable = kept_blocks.len().saturating_sub(1);
                    let max_sealable_kept = match first_pending_kept_idx {
                        Some(p) => base_sealable.min(p),
                        None if snapshot.has_pending_media => 0,
                        None => base_sealable,
                    };
                    let sealed_count = kept_blocks[..max_sealable_kept]
                        .iter()
                        .filter(|(m, _)| !m.is_empty())
                        .count();
                    self.emit_blocks_up_to(sealed_count, &mut events);
                }
            }
        } else if !self.using_block_mode {
            if snapshot.has_pending_media {
                self.seen_activity = true;
            }
            let new_markdown = if snapshot.response_html.trim().is_empty() {
                String::new()
            } else {
                let cleaned = strip_confirmation_card_html(&snapshot.response_html);
                html_to_markdown(&cleaned)
            };

            if !new_markdown.is_empty() {
                self.seen_activity = true;
                self.latest_markdown = new_markdown.clone();

                if self.delivery_mode == DeliveryMode::Stream && !snapshot.has_pending_media {
                    if self.emitted_markdown.is_empty() {
                        let chunk = if self.accumulated_prefix_markdown.is_empty() {
                            new_markdown.clone()
                        } else {
                            format!("\n\n{}", new_markdown)
                        };
                        if !chunk.trim().is_empty() {
                            self.answer_streaming_started = true;
                        }
                        events.push(CaptureEvent::MessageChunk(chunk));
                        self.emitted_markdown = new_markdown.clone();
                    } else if new_markdown.starts_with(&self.emitted_markdown)
                        && new_markdown.len() > self.emitted_markdown.len()
                    {
                        let delta = &new_markdown[self.emitted_markdown.len()..];
                        if !delta.trim().is_empty() {
                            self.answer_streaming_started = true;
                        }
                        events.push(CaptureEvent::MessageChunk(delta.to_string()));
                        self.emitted_markdown = new_markdown.clone();
                    }
                }
            }
        }

        // Clear post-confirm change wait as soon as Gemini Web starts generating, opens a new turn,
        // emits new content, or presents a new confirmation card instance (including identical text
        // in a new turn or at a new card index within the same turn).
        if self.post_confirm_waiting_for_change {
            let changed = snapshot.is_generating
                || self.latest_markdown != self.post_confirm_baseline_markdown
                || self.emitted_thoughts != self.post_confirm_baseline_thoughts
                || self.active_turn_id != self.post_confirm_baseline_turn_id
                || snapshot
                    .active_confirmation_card
                    .as_ref()
                    .map(|c| {
                        let key = self.confirmation_dedup_key(snapshot, c);
                        !self.prompted_card_fingerprints.contains(&key)
                    })
                    .unwrap_or(false);
            if changed {
                self.post_confirm_waiting_for_change = false;
                self.stable_poll_count = 0;
            }
        }

        // Phase 2.5: Interactive confirmation card interception (before settling!)
        if let Some(card) = &snapshot.active_confirmation_card {
            let dedup_key = self.confirmation_dedup_key(snapshot, card);
            let is_new_card = !self.prompted_card_fingerprints.contains(&dedup_key)
                && self.prompted_card_count < self.max_confirmation_prompts;
            if is_new_card {
                self.seen_activity = true;
                self.stable_poll_count = 0;
                let card_sig = (dedup_key.clone(), self.latest_markdown.clone());
                if self.pending_card_signature.as_ref() == Some(&card_sig) {
                    self.pending_card_stable_polls += 1;
                } else {
                    self.pending_card_signature = Some(card_sig);
                    self.pending_card_stable_polls = 1;
                }

                // Wait briefly for the card body & preceding text to settle before interrupting,
                // while still triggering even if Gemini Web keeps streaming indicators active while awaiting click.
                // Clamp to a fast small window so higher DEFAULT_STABLE_POLLS never slows down permission cards.
                let required_card_polls = if snapshot.is_generating {
                    self.stable_polls_required.min(3).max(2)
                } else {
                    self.stable_polls_required.min(2).max(1)
                };

                if self.pending_card_stable_polls >= required_card_polls {
                    self.flush_unemitted_markdown(&mut events);
                    self.prompted_card_fingerprints.insert(dedup_key);
                    self.prompted_card_count += 1;
                    self.pending_card_signature = None;
                    self.pending_card_stable_polls = 0;
                    self.last_observed_signature = None;
                    return StepOutcome::ConfirmationRequired {
                        events,
                        card: card.clone(),
                    };
                }

                return StepOutcome::Continue(events);
            }
        } else {
            self.pending_card_signature = None;
            self.pending_card_stable_polls = 0;
        }

        if snapshot.is_generating {
            self.seen_activity = true;
            self.stable_poll_count = 0;
            self.pending_media_wait_polls = 0;
            self.last_observed_signature =
                Some((snapshot.thought_items.clone(), self.latest_markdown.clone()));
            return StepOutcome::Continue(events);
        }

        // Bounded grace wait after text generation stops if an image skeleton/download is
        // still materializing in the DOM. Never deadlocks on permanently broken images.
        let effective_pending_media = snapshot.has_pending_media || any_block_pending_media;
        if effective_pending_media {
            self.seen_activity = true;
            self.pending_media_wait_polls = self.pending_media_wait_polls.saturating_add(1);
        } else {
            self.pending_media_wait_polls = 0;
        }
        let waiting_for_pending_media =
            effective_pending_media && self.pending_media_wait_polls < self.pending_media_grace_polls;
        let pending_media_timed_out =
            effective_pending_media && self.pending_media_wait_polls >= self.pending_media_grace_polls;

        // While waiting for a pending image after text stops generating, still stream any
        // finalized blocks strictly preceding the first pending image block.
        if waiting_for_pending_media
            && self.using_block_mode
            && self.delivery_mode == DeliveryMode::Stream
        {
            if let Some(safe_prefix) = first_pending_non_empty_idx {
                self.emit_blocks_up_to(safe_prefix, &mut events);
            }
        }

        // Not actively generating: track stabilization across consecutive polls.
        // Guard against premature empty completion during brief Phase 1 -> Phase 2 DOM transitions:
        // require `empty_grace_polls` when no markdown text has arrived yet.
        let current_sig = (snapshot.thought_items.clone(), self.latest_markdown.clone());
        let has_markdown =
            !self.latest_markdown.is_empty() || !self.accumulated_prefix_markdown.is_empty();
        let has_answer_content = has_markdown || self.emitted_media_attachment;
        let has_meaningful_output = has_answer_content || self.seen_activity;

        if has_meaningful_output {
            if self.last_observed_signature.as_ref() == Some(&current_sig) {
                self.stable_poll_count += 1;
            } else {
                self.last_observed_signature = Some(current_sig);
                self.stable_poll_count = 1;
            }
        }

        let base_required_polls = if self.post_confirm_waiting_for_change {
            self.post_confirm_grace_polls
        } else if pending_media_timed_out {
            // Bounded media wait expired: settle cleanly without deadlocking even if an
            // image-only turn had `completion_confirmed == Some(false)` or empty text.
            self.stable_polls_required
        } else if !has_answer_content {
            if snapshot.completion_confirmed == Some(false) {
                // Multi-step thinking / MCP tool pause before completion bar appears:
                // NEVER prematurely settle empty; wait for answer or turn timeout.
                usize::MAX
            } else {
                self.empty_grace_polls
            }
        } else if snapshot.completion_confirmed == Some(false) {
            self.unconfirmed_settle_polls
        } else {
            self.stable_polls_required
        };

        let required_polls = if !self.post_confirm_waiting_for_change
            && has_markdown
            && looks_like_truncated_tail(&self.latest_markdown)
        {
            base_required_polls.saturating_add(DEFAULT_TRUNCATED_TAIL_EXTRA_POLLS)
        } else {
            base_required_polls
        };

        if has_meaningful_output
            && !waiting_for_pending_media
            && self.stable_poll_count >= required_polls
        {
            self.flush_unemitted_markdown(&mut events);

            return StepOutcome::Done {
                events,
                full_markdown: self.full_markdown(),
                thoughts: self.emitted_thoughts.clone(),
            };
        }

        StepOutcome::Continue(events)
    }

    fn confirmation_dedup_key(&self, snapshot: &DomSnapshot, card: &ConfirmationCard) -> String {
        let turn_key = snapshot
            .turn_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.active_turn_id.as_deref())
            .unwrap_or("");
        match card.card_index {
            Some(idx) => format!("{}#{}#{}", turn_key, idx, card.fingerprint),
            None => format!("{}#{}", turn_key, card.fingerprint),
        }
    }

    fn roll_over_to_new_turn(&mut self, new_tid: &str) {
        if !self.latest_markdown.is_empty() {
            if self.accumulated_prefix_markdown.is_empty() {
                self.accumulated_prefix_markdown = self.latest_markdown.clone();
            } else {
                self.accumulated_prefix_markdown.push_str("\n\n");
                self.accumulated_prefix_markdown
                    .push_str(&self.latest_markdown);
            }
        }
        self.active_turn_id = Some(new_tid.to_string());
        self.emitted_block_count = 0;
        self.emitted_blocks_snapshot.clear();
        self.latest_blocks_md.clear();
        self.emitted_markdown.clear();
        self.latest_markdown.clear();
        self.seen_headings.clear();
        self.emitted_timeline_keys.clear();
        self.emitted_heading = None;
        self.emitted_complete = false;
        self.answer_streaming_started = false;
        self.pending_media_wait_polls = 0;
        self.prompted_card_fingerprints.clear();
        self.pending_card_signature = None;
        self.pending_card_stable_polls = 0;
        self.stable_poll_count = 0;
        self.last_observed_signature = None;
        self.pending_turn_error = None;
        self.pending_turn_error_polls = 0;
    }

    fn flush_unemitted_markdown(&mut self, events: &mut Vec<CaptureEvent>) {
        if self.using_block_mode {
            match self.delivery_mode {
                DeliveryMode::Final => {
                    let total = self.latest_blocks_md.len();
                    if self.emitted_block_count < total {
                        let joined = self.latest_blocks_md[self.emitted_block_count..total]
                            .join("\n\n");
                        let needs_leading_sep = self.emitted_block_count > 0
                            || !self.accumulated_prefix_markdown.is_empty();
                        let chunk = if needs_leading_sep {
                            format!("\n\n{}", joined)
                        } else {
                            joined
                        };
                        if !chunk.trim().is_empty() {
                            self.answer_streaming_started = true;
                        }
                        events.push(CaptureEvent::MessageChunk(chunk));
                        self.emitted_blocks_snapshot = self.latest_blocks_md.clone();
                        self.emitted_block_count = total;
                    }
                }
                DeliveryMode::Stream => {
                    let total = self.latest_blocks_md.len();
                    self.emit_blocks_up_to(total, events);
                }
            }
        } else if !self.latest_markdown.is_empty() {
            if self.emitted_markdown.is_empty() {
                let chunk = if self.accumulated_prefix_markdown.is_empty() {
                    self.latest_markdown.clone()
                } else {
                    format!("\n\n{}", self.latest_markdown)
                };
                if !chunk.trim().is_empty() {
                    self.answer_streaming_started = true;
                }
                events.push(CaptureEvent::MessageChunk(chunk));
                self.emitted_markdown = self.latest_markdown.clone();
            } else if self.latest_markdown.starts_with(&self.emitted_markdown)
                && self.latest_markdown.len() > self.emitted_markdown.len()
            {
                let tail = &self.latest_markdown[self.emitted_markdown.len()..];
                if !tail.trim().is_empty() {
                    self.answer_streaming_started = true;
                }
                events.push(CaptureEvent::MessageChunk(tail.to_string()));
                self.emitted_markdown = self.latest_markdown.clone();
            }
        }
    }

    fn emit_blocks_up_to(&mut self, target_count: usize, events: &mut Vec<CaptureEvent>) {
        let limit = target_count.min(self.latest_blocks_md.len());
        while self.emitted_block_count < limit {
            let block = &self.latest_blocks_md[self.emitted_block_count];
            let needs_leading_sep =
                self.emitted_block_count > 0 || !self.accumulated_prefix_markdown.is_empty();
            let chunk = if needs_leading_sep {
                format!("\n\n{}", block)
            } else {
                block.clone()
            };
            if !chunk.trim().is_empty() {
                self.answer_streaming_started = true;
            }
            events.push(CaptureEvent::MessageChunk(chunk));
            if self.emitted_blocks_snapshot.len() == self.emitted_block_count {
                self.emitted_blocks_snapshot.push(block.clone());
            } else if self.emitted_block_count < self.emitted_blocks_snapshot.len() {
                self.emitted_blocks_snapshot[self.emitted_block_count] = block.clone();
            }
            self.emitted_block_count += 1;
        }
    }
}

/// Computes the newly arrived tail of an ordered thinking timeline.
/// Supports:
/// - Standard append-only growth (`[A, B]` -> `[A, B, C, B]`, allowing repeated tool calls)
/// - Capped rolling ticker windows (`[A, B, C]` -> `[B, C, D]`)
/// - In-place update of a growing step without re-emitting its unchanged prefix
/// - Flicker/collapse deduplication (no spam when an already-emitted slice repeats or empties)
fn diff_new_timeline_items<'a>(
    emitted_keys: &[String],
    incoming: &'a [(&'a str, String)],
) -> &'a [(&'a str, String)] {
    if incoming.is_empty() {
        return &[];
    }
    if emitted_keys.is_empty() {
        return incoming;
    }

    if incoming.len() >= 2 {
        if emitted_keys
            .windows(incoming.len())
            .any(|w| w.iter().zip(incoming.iter()).all(|(a, (_, b))| a == b))
        {
            return &[];
        }
    } else if emitted_keys
        .last()
        .map(|k| k == &incoming[0].1)
        .unwrap_or(false)
    {
        return &[];
    }

    // Longest suffix of `emitted_keys` matching a prefix of `incoming`
    let max_k = emitted_keys.len().min(incoming.len());
    let mut overlap = 0usize;
    for k in (1..=max_k).rev() {
        let suffix = &emitted_keys[emitted_keys.len() - k..];
        if suffix
            .iter()
            .zip(incoming[..k].iter())
            .all(|(a, (_, b))| a == b)
        {
            overlap = k;
            break;
        }
    }

    // Fallback for uncapped lists where the last step mutated in place
    if overlap == 0 {
        overlap = emitted_keys
            .iter()
            .zip(incoming.iter())
            .take_while(|(a, (_, b))| *a == b)
            .count();
    }

    &incoming[overlap..]
}

fn normalize_thought_key(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn is_complete_thought_marker(key: &str) -> bool {
    let stripped = key
        .trim_start_matches(|c: char| {
            matches!(c, '✓' | '✔' | '☑' | '•' | '-' | '–' | '—') || c.is_whitespace()
        })
        .trim();
    matches!(stripped, "complete" | "completed" | "完成")
}

/// Heuristic detector for replies cut off mid-sentence or mid-token while Chromium's
/// background tab timer throttling delays the final progressive DOM text-reveal tick.
/// Returns `true` when the tail has an unclosed fenced code block, a trailing mid-phrase
/// connector/operator, an odd count of `**` or unescaped `` ` `` on the final line, or
/// an unclosed opening bracket/quote on the final line.
pub fn looks_like_truncated_tail(markdown: &str) -> bool {
    let trimmed = markdown.trim_end();
    if trimmed.is_empty() {
        return false;
    }

    let mut in_fence: Option<(char, usize)> = None;
    let mut last_non_empty_line = "";
    let mut last_line_closed_fence = false;

    for raw_line in trimmed.lines() {
        let t = raw_line.trim();
        if t.is_empty() {
            continue;
        }
        last_non_empty_line = t;
        last_line_closed_fence = false;

        if let Some((fc, flen)) = in_fence {
            let count = t.chars().take_while(|&c| c == fc).count();
            if count >= flen && t[count * fc.len_utf8()..].trim().is_empty() {
                in_fence = None;
                last_line_closed_fence = true;
            }
        } else if let Some(first) = t.chars().next() {
            if matches!(first, '`' | '~') {
                let count = t.chars().take_while(|&c| c == first).count();
                if count >= 3 {
                    in_fence = Some((first, count));
                }
            }
        }
    }

    if in_fence.is_some() {
        return true;
    }

    if last_line_closed_fence || last_non_empty_line.is_empty() {
        return false;
    }

    if last_non_empty_line.ends_with("->")
        || matches!(
            last_non_empty_line.chars().last(),
            Some('+' | '/' | '、' | '，' | ',' | '：' | ':' | '—')
        )
    {
        return true;
    }

    let chars: Vec<char> = last_non_empty_line.chars().collect();
    let mut in_inline_code = false;
    let mut backtick_count = 0usize;
    let mut bold_marker_count = 0usize;
    let mut paren_ascii = 0usize;
    let mut paren_cjk = 0usize;
    let mut quote_curly = 0usize;
    let mut quote_corner = 0usize;
    let mut quote_book = 0usize;
    let mut bracket_ascii = 0usize;

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && !in_inline_code {
            i += 2;
            continue;
        }
        if ch == '`' {
            backtick_count += 1;
            in_inline_code = !in_inline_code;
            i += 1;
            continue;
        }
        if !in_inline_code {
            if ch == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
                bold_marker_count += 1;
                i += 2;
                continue;
            }
            match ch {
                '(' => paren_ascii += 1,
                ')' => paren_ascii = paren_ascii.saturating_sub(1),
                '（' => paren_cjk += 1,
                '）' => paren_cjk = paren_cjk.saturating_sub(1),
                '“' => quote_curly += 1,
                '”' => quote_curly = quote_curly.saturating_sub(1),
                '「' => quote_corner += 1,
                '」' => quote_corner = quote_corner.saturating_sub(1),
                '《' => quote_book += 1,
                '》' => quote_book = quote_book.saturating_sub(1),
                '[' => bracket_ascii += 1,
                ']' => bracket_ascii = bracket_ascii.saturating_sub(1),
                _ => {}
            }
        }
        i += 1;
    }

    if backtick_count % 2 == 1 || bold_marker_count % 2 == 1 {
        return true;
    }

    paren_ascii > 0
        || paren_cjk > 0
        || quote_curly > 0
        || quote_corner > 0
        || quote_book > 0
        || bracket_ascii > 0
}
