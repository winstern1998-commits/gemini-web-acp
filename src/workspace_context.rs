use crate::skills_index::SkillsIndex;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const DEFAULT_PER_TURN_PREFIX: &str = "@Http Only Sandbox Bridge";
pub const DEFAULT_MAX_GEMINI_MD_BYTES: usize = 32 * 1024;
pub const GEMINI_MD_SECTION_HEADING: &str = "### Workspace instructions (GEMINI.md)";

// Assumption: ORCA-A05 (see docs/ORCA_ASSUMPTIONS.md)
/// Strict allowlist of non-sensitive Orca host process environment variables.
/// NEVER reads arbitrary `std::env::vars()`, `ORCA_AGENT_SESSION_SPAWN_TOKEN`,
/// `ORCA_AGENT_SESSION_TOOL_TOKEN`, `ORCA_AGENT_LAUNCH_TOKEN`,
/// or any Project Settings secrets / API keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrcaHostEnv {
    pub agent_session_id: Option<String>,
    pub terminal_handle: Option<String>,
    pub chat_scratch_dir: Option<String>,
    pub cli_command: Option<String>,
    pub structured_session: bool,
}

impl OrcaHostEnv {
    pub fn from_process_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let clean = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let structured_session = clean("ORCA_STRUCTURED_SESSION")
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
            .unwrap_or(false);

        Self {
            agent_session_id: clean("ORCA_AGENT_SESSION_ID"),
            terminal_handle: clean("ORCA_TERMINAL_HANDLE"),
            chat_scratch_dir: clean("ORCA_CHAT_SCRATCH_DIR"),
            cli_command: clean("ORCA_CLI_COMMAND"),
            structured_session,
        }
    }
}

/// Multi-node Bridge target entry (analogous to an `~/.ssh/config` host alias).
/// Contains ONLY non-sensitive routing metadata — never store IPs, keys, or credentials.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeTarget {
    pub alias: String,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextDefaults {
    #[serde(default)]
    pub bridge_node: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub remote_cwd: Option<String>,
    #[serde(default)]
    pub per_turn_prefix: Option<String>,
    #[serde(default, alias = "prefix")]
    pub first_turn_prefix: Option<String>,
    #[serde(default)]
    pub inject_orca_host_env: Option<bool>,
    #[serde(default)]
    pub inject_skills_index: Option<bool>,
    #[serde(default)]
    pub inject_gemini_md: Option<bool>,
    #[serde(default)]
    pub include_cwd: Option<bool>,
    #[serde(default)]
    pub bot_mode: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextRule {
    pub path: String,
    #[serde(default)]
    pub bridge_node: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub remote_cwd: Option<String>,
    #[serde(default)]
    pub per_turn_prefix: Option<String>,
    #[serde(default, alias = "prefix")]
    pub first_turn_prefix: Option<String>,
    #[serde(default)]
    pub inject_orca_host_env: Option<bool>,
    #[serde(default)]
    pub inject_skills_index: Option<bool>,
    #[serde(default)]
    pub inject_gemini_md: Option<bool>,
    #[serde(default)]
    pub include_cwd: Option<bool>,
    #[serde(default)]
    pub bot_mode: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextsConfig {
    #[serde(default)]
    pub local_bridge_node: Option<String>,
    #[serde(default)]
    pub targets: Vec<BridgeTarget>,
    #[serde(default)]
    pub default: Option<WorkspaceContextDefaults>,
    #[serde(default)]
    pub rules: Vec<WorkspaceContextRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspaceContext {
    pub cwd: String,
    pub bridge_node: Option<String>,
    pub local_bridge_node: Option<String>,
    pub target_alias: Option<String>,
    pub remote_cwd: Option<String>,
    pub remote_os: Option<String>,
    pub targets: Vec<BridgeTarget>,
    pub per_turn_prefix: Option<String>,
    pub first_turn_prefix: Option<String>,
    pub inject_orca_host_env: bool,
    pub inject_skills_index: bool,
    pub inject_gemini_md: bool,
    pub include_cwd: bool,
    pub bot_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedPrompt {
    pub effective_text: String,
    pub injected_first_turn_context: bool,
    pub injected_per_turn_prefix: bool,
}

// Assumption: ORCA-A05 (see docs/ORCA_ASSUMPTIONS.md)
/// Detect whether `cwd` is an Orca Bot workspace:
/// 1. Path matches `/.orca/bots/<name>` (slash-normalized, case-insensitive on Windows), OR
/// 2. Directory contains both `bot.json` and `SOUL.md` (read-only existence check; never reads secrets).
pub fn is_orca_bot_workspace(cwd: &str) -> bool {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let norm = normalize_path_for_match(trimmed);
    let lower = norm.to_ascii_lowercase();
    if let Some(idx) = lower.find("/.orca/bots/") {
        let rest = &lower[idx + "/.orca/bots/".len()..];
        let bot_name = rest.split('/').next().unwrap_or("");
        if !bot_name.is_empty() {
            return true;
        }
    }
    let dir = Path::new(trimmed);
    dir.join("bot.json").is_file() && dir.join("SOUL.md").is_file()
}

// Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
/// Detect whether `cwd` belongs to an Orca `acp-tool-free` isolated run directory
/// (e.g. `.../acp-tool-free/run-xxxxxx`). Works identically on Windows and POSIX paths.
pub fn is_orca_tool_free_cwd(cwd: &Path) -> bool {
    let raw = cwd.to_string_lossy();
    raw.split(['/', '\\'])
        .any(|seg| seg.eq_ignore_ascii_case("acp-tool-free"))
}

// Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
/// Detect Orca's Memory Tidy-up maintenance prompt.
pub fn is_orca_tidy_up_prompt(prompt: &str) -> bool {
    let trimmed = prompt.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("tidy-up: tidy your memory") {
        return false;
    }
    trimmed.contains("BEGIN MEMORY.md") && trimmed.contains("END MEMORY.md")
}

// Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
/// Concise formatting and net-added-line budget reminder appended to Orca Memory Tidy-up prompts.
pub const ORCA_TIDY_UP_FORMATTING_NOTE: &str = "[Formatting note: Keep new net added lines in MEMORY.md to at most 6 per run (Orca rejects runs adding more than removed+6 lines), preserve the exact header line including memory/<topic>.md, and leave a blank line before every END marker.]";

// Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
/// Append a concise formatting/budget reminder to Orca Memory Tidy-up prompts to guard
/// Orca's hidden `added.length <= removed.length + 6` (`tidyUpTooManyAdded`) validation cap
/// and Gemini Web CommonMark quirks. Strict no-op on non-Tidy-up prompts.
pub fn augment_orca_tidy_up_prompt(prompt: &str) -> String {
    if !is_orca_tidy_up_prompt(prompt) {
        return prompt.to_string();
    }
    if prompt.contains(ORCA_TIDY_UP_FORMATTING_NOTE) {
        return prompt.to_string();
    }
    format!("{}\n\n{}", prompt.trim_end(), ORCA_TIDY_UP_FORMATTING_NOTE)
}

// Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
/// Heuristic check for whether a reply inside an `acp-tool-free` run contains
/// Orca Memory Tidy-up protocol markers.
pub fn looks_like_orca_tidy_up_reply(text: &str) -> bool {
    text.contains("BEGIN MEMORY.md")
        || text.contains("END MEMORY.md")
        || text.contains("MEMORY.md unchanged")
        || text.contains("BEGIN REPLACED")
        || text.contains("END REPLACED")
}

// Assumption: ORCA-A02 (see docs/ORCA_ASSUMPTIONS.md)
/// Normalize an Orca Memory Tidy-up reply so protocol markers (`BEGIN <target>`,
/// `END <target>`, and `MEMORY.md unchanged`) always appear cleanly on their own lines:
/// 1. Unwraps a single outer fenced code block (e.g. ```` ```markdown ... ``` ````).
/// 2. Preserves `MEMORY.md unchanged` cleanly (stripping accidental bold/backticks/fence).
/// 3. Strips Markdown emphasis/backtick wrappers around protocol markers.
/// 4. Splits glued `BEGIN <target> <content>`, `<content> END <target>`, and
///    `END <target> BEGIN <next_target>` onto separate lines.
/// 5. Restores swallowed `memory/.md` -> `memory/<topic>.md` placeholders stripped by
///    Gemini Web's HTML renderer (`GEMINI-A01`).
pub fn normalize_orca_tidy_up_reply(text: &str) -> String {
    let normalized_newlines = text.replace("\r\n", "\n").replace('\r', "\n");
    let unwrapped = unwrap_single_outer_code_fence(&normalized_newlines);

    if strip_emphasis_wrappers(unwrapped.trim()) == "MEMORY.md unchanged" {
        return "MEMORY.md unchanged".to_string();
    }

    let mut out_lines: Vec<String> = Vec::new();
    for line in unwrapped.split('\n') {
        normalize_tidy_up_line(line, &mut out_lines);
    }
    for line in &mut out_lines {
        if line.contains("memory/.md") {
            *line = restore_swallowed_topic_placeholder(line);
        }
    }
    out_lines.join("\n")
}

// Assumption: GEMINI-A01 (see docs/ORCA_ASSUMPTIONS.md)
/// Restore `memory/.md` -> `memory/<topic>.md` when Gemini Web's Markdown-to-DOM
/// renderer strips the unescaped `<topic>` HTML-like placeholder from Orca's
/// default `MEMORY.md` header (`Longer notes go in memory/<topic>.md.`) or echoed
/// template literals (`BEGIN memory/.md` / `END memory/.md`).
/// Never alters valid topic paths such as `memory/nas.md` or `memory/release.md`.
fn restore_swallowed_topic_placeholder(line: &str) -> String {
    const NEEDLE: &str = "memory/.md";
    const REPLACEMENT: &str = "memory/<topic>.md";
    if !line.contains(NEEDLE) {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 16);
    let mut rest = line;
    let mut prev_char: Option<char> = None;
    while let Some(idx) = rest.find(NEEDLE) {
        let prefix = &rest[..idx];
        out.push_str(prefix);
        if let Some(ch) = prefix.chars().next_back() {
            prev_char = Some(ch);
        }
        let after = &rest[idx + NEEDLE.len()..];
        let next_char = after.chars().next();
        let left_ok =
            prev_char.map_or(true, |c| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
        let right_ok = next_char.map_or(true, |c| !c.is_ascii_alphanumeric() && c != '_');
        if left_ok && right_ok {
            out.push_str(REPLACEMENT);
        } else {
            out.push_str(NEEDLE);
        }
        prev_char = Some('d');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn unwrap_single_outer_code_fence(s: &str) -> &str {
    let trimmed = s.trim();
    let fence_char = if trimmed.starts_with("```") {
        '`'
    } else if trimmed.starts_with("~~~") {
        '~'
    } else {
        return s;
    };

    let Some(first_nl) = trimmed.find('\n') else {
        return s;
    };
    let opening = &trimmed[..first_nl];
    let fence_len = opening.chars().take_while(|&c| c == fence_char).count();
    if fence_len < 3 {
        return s;
    }
    let info = opening[fence_len..].trim();
    if fence_char == '`' && info.contains('`') {
        return s;
    }

    let Some(last_nl) = trimmed.rfind('\n') else {
        return s;
    };
    if last_nl <= first_nl {
        return s;
    }
    let closing = trimmed[last_nl + 1..].trim();
    if closing.len() < fence_len || !closing.chars().all(|c| c == fence_char) {
        return s;
    }

    let interior = &trimmed[first_nl + 1..last_nl];
    for line in interior.split('\n') {
        let lt = line.trim();
        if lt.len() >= fence_len && lt.chars().all(|c| c == fence_char) {
            return s;
        }
    }

    interior
}

fn strip_emphasis_wrappers(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        let next = if let Some(inner) = trimmed.strip_prefix("**").and_then(|r| r.strip_suffix("**"))
        {
            inner
        } else if let Some(inner) = trimmed.strip_prefix("__").and_then(|r| r.strip_suffix("__")) {
            inner
        } else if let Some(inner) = trimmed.strip_prefix('`').and_then(|r| r.strip_suffix('`')) {
            inner
        } else if let Some(inner) = trimmed.strip_prefix('*').and_then(|r| r.strip_suffix('*')) {
            inner
        } else if let Some(inner) = trimmed.strip_prefix('_').and_then(|r| r.strip_suffix('_')) {
            inner
        } else {
            return trimmed;
        };
        if next.trim().is_empty() {
            return trimmed;
        }
        s = next;
    }
}

fn is_valid_tidy_up_target(target: &str) -> bool {
    if target == "MEMORY.md" || target == "REPLACED" {
        return true;
    }
    if let Some(rest) = target.strip_prefix("memory/") {
        if let Some(slug) = rest.strip_suffix(".md") {
            return !slug.is_empty()
                && !slug.contains("..")
                && slug.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        }
    }
    false
}

fn parse_standalone_tidy_up_marker(raw: &str) -> Option<(&'static str, String)> {
    let cleaned = strip_emphasis_wrappers(raw);
    let (kw, rest) = if let Some(r) = cleaned.strip_prefix("BEGIN") {
        ("BEGIN", r)
    } else if let Some(r) = cleaned.strip_prefix("END") {
        ("END", r)
    } else {
        return None;
    };
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let target = rest.trim();
    if target.contains(char::is_whitespace) || !is_valid_tidy_up_target(target) {
        return None;
    }
    Some((kw, target.to_string()))
}

fn strip_leading_tidy_up_marker(s: &str) -> Option<(&'static str, String, &str)> {
    let trimmed = s.trim_start();
    for delim in ["**", "__", "`", "*", "_"] {
        if let Some(after_open) = trimmed.strip_prefix(delim) {
            if let Some(close_idx) = after_open.find(delim) {
                let inner = &after_open[..close_idx];
                let after = &after_open[close_idx + delim.len()..];
                if after.is_empty() || after.starts_with(char::is_whitespace) {
                    if let Some((kw, target)) = parse_standalone_tidy_up_marker(inner) {
                        return Some((kw, target, after));
                    }
                }
            }
        }
    }

    let (kw, after_kw) = if let Some(r) = trimmed.strip_prefix("BEGIN") {
        ("BEGIN", r)
    } else if let Some(r) = trimmed.strip_prefix("END") {
        ("END", r)
    } else {
        return None;
    };
    if !after_kw.starts_with(char::is_whitespace) {
        return None;
    }
    let after_ws = after_kw.trim_start();
    let end_idx = after_ws
        .find(char::is_whitespace)
        .unwrap_or(after_ws.len());
    let target = &after_ws[..end_idx];
    if !is_valid_tidy_up_target(target) {
        return None;
    }
    let rest = &after_ws[end_idx..];
    Some((kw, target.to_string(), rest))
}

fn is_marker_boundary_prev(ch: char) -> bool {
    !ch.is_ascii_alphanumeric() && ch != '_'
}

fn split_inline_end_then_begin(line: &str) -> Option<(&str, String, &str)> {
    let mut prev_boundary = true;
    for (idx, ch) in line.char_indices() {
        if prev_boundary && !ch.is_whitespace() {
            if let Some(("END", target, rest)) = strip_leading_tidy_up_marker(&line[idx..]) {
                if rest.starts_with(char::is_whitespace) {
                    let next_trimmed = rest.trim_start();
                    if let Some(("BEGIN", _, _)) = strip_leading_tidy_up_marker(next_trimmed) {
                        return Some((&line[..idx], format!("END {}", target), next_trimmed));
                    }
                }
            }
        }
        prev_boundary = is_marker_boundary_prev(ch);
    }
    None
}

fn strip_trailing_end_marker(line: &str) -> Option<(&str, String)> {
    let trimmed_end = line.trim_end();
    let mut prev_boundary = false;
    for (idx, ch) in trimmed_end.char_indices() {
        if idx > 0 && prev_boundary && !ch.is_whitespace() {
            if let Some(("END", target)) = parse_standalone_tidy_up_marker(&trimmed_end[idx..]) {
                return Some((&trimmed_end[..idx], format!("END {}", target)));
            }
        }
        prev_boundary = is_marker_boundary_prev(ch);
    }
    None
}

fn normalize_tidy_up_line(line: &str, out: &mut Vec<String>) {
    if let Some((kw, target)) = parse_standalone_tidy_up_marker(line.trim()) {
        out.push(format!("{} {}", kw, target));
        return;
    }

    if let Some((kw, target, rest)) = strip_leading_tidy_up_marker(line) {
        out.push(format!("{} {}", kw, target));
        let rest_trimmed = rest.trim_start();
        if !rest_trimmed.is_empty() {
            normalize_tidy_up_line(rest_trimmed, out);
        }
        return;
    }

    if let Some((before, end_marker, after)) = split_inline_end_then_begin(line) {
        let before_trimmed = before.trim_end();
        if !before_trimmed.is_empty() {
            out.push(before_trimmed.to_string());
        }
        out.push(end_marker);
        if !after.is_empty() {
            normalize_tidy_up_line(after, out);
        }
        return;
    }

    if let Some((before, end_marker)) = strip_trailing_end_marker(line) {
        let before_trimmed = before.trim_end();
        if !before_trimmed.is_empty() {
            out.push(before_trimmed.to_string());
        }
        out.push(end_marker);
        return;
    }

    out.push(line.to_string());
}

impl WorkspaceContextsConfig {
    /// Load optional workspace context rules from disk only.
    /// Returns `Ok(None)` (strict NO-OP) if disabled or if the config file does not exist.
    pub fn load(
        enabled: bool,
        explicit_path: Option<&Path>,
        data_dir: &Path,
    ) -> Result<Option<(Self, PathBuf)>, String> {
        if !enabled {
            return Ok(None);
        }

        let path = match explicit_path {
            Some(p) => {
                if !p.exists() {
                    return Ok(None);
                }
                p.to_path_buf()
            }
            None => {
                let default_path = data_dir.join("workspace-contexts.json");
                if !default_path.exists() {
                    return Ok(None);
                }
                default_path
            }
        };

        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "Failed to read workspace contexts file '{}': {}",
                path.display(),
                e
            )
        })?;
        if raw.trim().is_empty() {
            return Ok(Some((Self::default(), path)));
        }

        // Accept either `{ "local_bridge_node": ..., "targets": [...], "default": ..., "rules": [...] }`
        // or a bare JSON array `[...]`
        let cfg = if raw.trim_start().starts_with('[') {
            let rules: Vec<WorkspaceContextRule> = serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Failed to parse workspace contexts array '{}': {}",
                    path.display(),
                    e
                )
            })?;
            Self {
                local_bridge_node: None,
                targets: Vec::new(),
                default: None,
                rules,
            }
        } else {
            serde_json::from_str::<Self>(&raw).map_err(|e| {
                format!(
                    "Failed to parse workspace contexts JSON '{}': {}",
                    path.display(),
                    e
                )
            })?
        };

        Ok(Some((cfg, path)))
    }

    /// Load optional workspace context rules, applying optional env baselines
    /// (`GEMINI_WEB_ACP_BRIDGE_NODE` / `GEMINI_WEB_ACP_PER_TURN_PREFIX`).
    /// File `default` and path `rules` always override env baselines.
    /// Returns `Ok(None)` when disabled or when neither file nor env baselines are present.
    pub fn load_with_env_defaults(
        enabled: bool,
        explicit_path: Option<&Path>,
        data_dir: &Path,
        env_bridge_node: Option<&str>,
        env_per_turn_prefix: Option<&str>,
    ) -> Result<Option<(Self, String)>, String> {
        if !enabled {
            return Ok(None);
        }

        let clean_node = env_bridge_node
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let env_prefix = env_per_turn_prefix.map(|s| s.trim().to_string());
        let has_env_baseline = clean_node.is_some()
            || env_prefix.as_deref().map(|s| !s.is_empty()).unwrap_or(false);

        let env_defaults = if has_env_baseline {
            let resolved_prefix = match env_prefix {
                Some(p) => Some(p),
                None if clean_node.is_some() => Some(DEFAULT_PER_TURN_PREFIX.to_string()),
                None => None,
            };
            Some(WorkspaceContextDefaults {
                bridge_node: clean_node.clone(),
                target: None,
                remote_cwd: None,
                per_turn_prefix: resolved_prefix,
                first_turn_prefix: None,
                inject_orca_host_env: if clean_node.is_some() {
                    Some(true)
                } else {
                    None
                },
                inject_skills_index: None,
                inject_gemini_md: None,
                include_cwd: if clean_node.is_some() {
                    Some(true)
                } else {
                    None
                },
                bot_mode: None,
            })
        } else {
            None
        };

        match Self::load(enabled, explicit_path, data_dir)? {
            Some((mut cfg, path)) => {
                if let Some(env_def) = env_defaults {
                    cfg.default = Some(match cfg.default {
                        Some(file_def) => merge_defaults(&env_def, &file_def),
                        None => env_def,
                    });
                }
                Ok(Some((cfg, path.display().to_string())))
            }
            None => {
                if let Some(env_def) = env_defaults {
                    Ok(Some((
                        Self {
                            local_bridge_node: clean_node,
                            targets: Vec::new(),
                            default: Some(env_def),
                            rules: Vec::new(),
                        },
                        "environment defaults".to_string(),
                    )))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Find a configured Bridge target by alias (case-insensitive).
    pub fn find_target(&self, alias: &str) -> Option<&BridgeTarget> {
        let needle = alias.trim();
        if needle.is_empty() {
            return None;
        }
        self.targets
            .iter()
            .find(|t| t.alias.trim().eq_ignore_ascii_case(needle))
    }

    /// Find the longest-prefix (or exact) concrete path rule matching `cwd`.
    /// Wildcard rules (`path == "*"`) are NOT returned by `match_rule`; they act as a fallback in `resolve_for_cwd`.
    pub fn match_rule(&self, cwd: &str) -> Option<&WorkspaceContextRule> {
        let norm_cwd = normalize_path_for_match(cwd);
        if norm_cwd.is_empty() {
            return None;
        }

        let mut best: Option<(usize, &WorkspaceContextRule)> = None;
        for rule in &self.rules {
            if rule.path.trim() == "*" {
                continue;
            }
            let norm_rule = normalize_path_for_match(&rule.path);
            if norm_rule.is_empty() {
                continue;
            }
            if is_path_prefix_match(&norm_cwd, &norm_rule) {
                let score = norm_rule.len();
                if best.map(|(b, _)| score > b).unwrap_or(true) {
                    best = Some((score, rule));
                }
            }
        }
        best.map(|(_, r)| r)
    }

    fn wildcard_rule(&self) -> Option<&WorkspaceContextRule> {
        self.rules.iter().find(|r| r.path.trim() == "*")
    }

    /// Resolve effective settings for `cwd`:
    /// `concrete path rule` > `wildcard "*" rule` > `default`.
    /// Any field left `None` in a more specific layer inherits from the lower layer;
    /// an explicit empty string `""` disables that field.
    pub fn resolve_for_cwd(&self, cwd: &str) -> Option<ResolvedWorkspaceContext> {
        // Assumption: ORCA-A01 (see docs/ORCA_ASSUMPTIONS.md)
        // Never inject Bridge/Bot/host-env context into Orca's isolated `acp-tool-free` runs.
        if is_orca_tool_free_cwd(Path::new(cwd.trim())) {
            return None;
        }
        let matched = self.match_rule(cwd);
        let wildcard = self.wildcard_rule();

        if matched.is_none() && wildcard.is_none() && self.default.is_none() {
            return None;
        }

        let mut acc = self.default.clone().unwrap_or_default();
        if acc.inject_orca_host_env == Some(false) && acc.include_cwd.is_none() {
            acc.include_cwd = Some(false);
        }
        if let Some(w) = wildcard {
            acc = merge_rule_into_defaults(&acc, w);
        }
        if let Some(r) = matched {
            acc = merge_rule_into_defaults(&acc, r);
        }

        let explicit_local_node = non_empty_trimmed(self.local_bridge_node.as_deref());
        let raw_target_alias = non_empty_trimmed(acc.target.as_deref());
        let resolved_target = raw_target_alias
            .as_deref()
            .and_then(|alias| self.find_target(alias))
            .cloned();

        // Minor #2: unknown target alias warns and does NOT enter cross-machine mode
        if let Some(alias) = raw_target_alias.as_deref() {
            if resolved_target.is_none() {
                eprintln!(
                    "[gemini-web-acp] warning: unknown Bridge target alias '{}' for cwd '{}'; falling back to default bridge_node",
                    alias,
                    cwd.trim()
                );
            }
        }
        let target_alias = resolved_target.as_ref().map(|t| t.alias.clone());

        // Minor #3: precedence so a wildcard "*" rule's `bridge_node` never shadows a concrete path rule's `target`:
        // 1. Concrete rule's explicit `bridge_node`
        // 2. Concrete rule's resolved `target.node_id`
        // 3. Wildcard rule's explicit `bridge_node`
        // 4. Wildcard/default's resolved `target.node_id`
        // 5. Inherited `default.bridge_node`
        let concrete_explicit_bridge = matched.and_then(|r| r.bridge_node.as_deref());
        let concrete_has_target = matched
            .and_then(|r| non_empty_trimmed(r.target.as_deref()))
            .is_some();
        let wildcard_explicit_bridge = wildcard.and_then(|w| w.bridge_node.as_deref());

        let bridge_node = if let Some(explicit) = concrete_explicit_bridge {
            non_empty_trimmed(Some(explicit))
        } else if concrete_has_target {
            if let Some(t) = &resolved_target {
                non_empty_trimmed(Some(&t.node_id))
            } else {
                non_empty_trimmed(acc.bridge_node.as_deref())
            }
        } else if let Some(explicit) = wildcard_explicit_bridge {
            non_empty_trimmed(Some(explicit))
        } else if let Some(t) = &resolved_target {
            non_empty_trimmed(Some(&t.node_id))
        } else {
            non_empty_trimmed(acc.bridge_node.as_deref())
        };

        let remote_cwd = non_empty_trimmed(acc.remote_cwd.as_deref()).or_else(|| {
            resolved_target
                .as_ref()
                .and_then(|t| non_empty_trimmed(t.default_cwd.as_deref()))
        });
        let remote_os = resolved_target
            .as_ref()
            .and_then(|t| non_empty_trimmed(t.os.as_deref()));

        // Only fall back local_bridge_node to default.bridge_node when cross-machine target/remote_cwd is active
        // so legacy v0.4 rule-level `bridge_node` overrides remain 100% backward compatible.
        let local_bridge_node = explicit_local_node.or_else(|| {
            if target_alias.is_some() || remote_cwd.is_some() {
                self.default
                    .as_ref()
                    .and_then(|d| non_empty_trimmed(d.bridge_node.as_deref()))
            } else {
                None
            }
        });

        let per_turn_prefix = non_empty_trimmed(acc.per_turn_prefix.as_deref());
        let first_turn_prefix = non_empty_trimmed(acc.first_turn_prefix.as_deref());
        let inject_orca_host_env = acc.inject_orca_host_env.unwrap_or(false);
        let inject_skills_index = inject_orca_host_env && acc.inject_skills_index.unwrap_or(true);
        let inject_gemini_md = acc.inject_gemini_md.unwrap_or(true);
        let include_cwd = acc.include_cwd.unwrap_or(inject_orca_host_env);
        let trimmed_cwd = cwd.trim().to_string();
        let bot_mode = acc
            .bot_mode
            .unwrap_or_else(|| is_orca_bot_workspace(&trimmed_cwd));

        Some(ResolvedWorkspaceContext {
            cwd: trimmed_cwd,
            bridge_node,
            local_bridge_node,
            target_alias,
            remote_cwd,
            remote_os,
            targets: self.targets.clone(),
            per_turn_prefix,
            first_turn_prefix,
            inject_orca_host_env,
            inject_skills_index,
            inject_gemini_md,
            include_cwd,
            bot_mode,
        })
    }

    /// Backward-compatible helper returning the first-turn prefix for `cwd`
    /// without process environment injection.
    pub fn build_prefix_for_cwd(&self, cwd: &str) -> Option<String> {
        let resolved = self.resolve_for_cwd(cwd)?;
        resolved.build_first_turn_context(&OrcaHostEnv::default(), None)
    }

    /// Compose the effective prompt text to send to Gemini Web for a given session turn
    /// without injecting a skills index.
    pub fn compose_prompt(
        &self,
        cwd: &str,
        payload_text: &str,
        is_first_turn: bool,
        has_images: bool,
        orca_env: &OrcaHostEnv,
    ) -> ComposedPrompt {
        self.compose_prompt_with_skills(cwd, payload_text, is_first_turn, has_images, orca_env, None)
    }

    /// Compose the effective prompt text with an optional pre-discovered skills index.
    pub fn compose_prompt_with_skills(
        &self,
        cwd: &str,
        payload_text: &str,
        is_first_turn: bool,
        has_images: bool,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
    ) -> ComposedPrompt {
        let Some(resolved) = self
            .resolve_for_cwd(cwd)
            .or_else(|| ResolvedWorkspaceContext::gemini_md_only(cwd))
        else {
            return ComposedPrompt {
                effective_text: payload_text.to_string(),
                injected_first_turn_context: false,
                injected_per_turn_prefix: false,
            };
        };
        resolved.compose_prompt_with_skills(
            payload_text,
            is_first_turn,
            has_images,
            orca_env,
            skills_index,
        )
    }
}

impl ResolvedWorkspaceContext {
    /// Minimal resolved context used when no workspace-contexts rule matched (or no config file exists),
    /// enabling Turn-1 `<cwd>/GEMINI.md` injection while skipping `acp-tool-free` directories.
    pub fn gemini_md_only(cwd: &str) -> Option<Self> {
        let trimmed = cwd.trim();
        if trimmed.is_empty() || is_orca_tool_free_cwd(Path::new(trimmed)) {
            return None;
        }
        Some(Self {
            cwd: trimmed.to_string(),
            bridge_node: None,
            local_bridge_node: None,
            target_alias: None,
            remote_cwd: None,
            remote_os: None,
            targets: Vec::new(),
            per_turn_prefix: None,
            first_turn_prefix: None,
            inject_orca_host_env: false,
            inject_skills_index: false,
            inject_gemini_md: true,
            include_cwd: false,
            bot_mode: false,
        })
    }

    pub fn is_cross_machine(&self) -> bool {
        if self.target_alias.is_some() || self.remote_cwd.is_some() {
            return true;
        }
        if let (Some(node), Some(local)) = (
            self.bridge_node.as_deref(),
            self.local_bridge_node.as_deref(),
        ) {
            return !node.eq_ignore_ascii_case(local);
        }
        false
    }

    pub fn build_first_turn_context(
        &self,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
    ) -> Option<String> {
        self.build_first_turn_context_for_payload(orca_env, skills_index, None)
    }

    fn build_first_turn_context_for_payload(
        &self,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
        payload_text: Option<&str>,
    ) -> Option<String> {
        let mut blocks: Vec<String> = Vec::new();
        let gemini_md_subsection = if self.inject_gemini_md && !self.cwd.is_empty() {
            read_workspace_gemini_md(Path::new(&self.cwd), DEFAULT_MAX_GEMINI_MD_BYTES)
                .filter(|body| {
                    !payload_text.is_some_and(|p| {
                        p.contains(GEMINI_MD_SECTION_HEADING) || p.contains(body.as_str())
                    })
                })
                .and_then(|body| format_gemini_md_subsection(&body))
        } else {
            None
        };

        if self.inject_orca_host_env {
            let mut lines: Vec<String> = Vec::new();
            lines.push("## Orca host environment".to_string());

            if self.bot_mode {
                let host_node = self
                    .local_bridge_node
                    .as_deref()
                    .or(self.bridge_node.as_deref());
                lines.push(
                    "This session runs as an **Orca Bot** inside local Orca, bridged to Gemini Web via gemini-web-acp."
                        .to_string(),
                );
                if let Some(node) = host_node {
                    lines.push(format!(
                        "- Local host execution bridge: use `Http Only Sandbox Bridge` on node `{}`.",
                        node
                    ));
                } else {
                    lines.push(
                        "- Local host execution bridge: use `Http Only Sandbox Bridge`."
                            .to_string(),
                    );
                }
                if self.include_cwd && !self.cwd.is_empty() {
                    lines.push(format!("- Bot home (Workspace CWD): {}", self.cwd));
                }
                append_whitelisted_orca_env_lines(&mut lines, orca_env);
                if let Some(node) = host_node {
                    lines.push(format!(
                        "- Bot execution rules: Any Bot-rule instructions to read/edit `SOUL.md`, `MEMORY.md`, `memory/`, `skills/`, or execute `orca bot ...`, `orca orchestration ...`, `gh ...`, or `orca linear ...` MUST be executed via `Http Only Sandbox Bridge` on node `{}` with `cwd = {}` instead of claiming no local access.",
                        node,
                        if self.cwd.is_empty() { "<Bot home>" } else { self.cwd.as_str() }
                    ));
                } else {
                    lines.push(
                        "- Bot execution rules: Any Bot-rule instructions to read/edit `SOUL.md`, `MEMORY.md`, `memory/`, `skills/`, or execute `orca bot ...`, `orca orchestration ...`, `gh ...`, or `orca linear ...` MUST be executed via `Http Only Sandbox Bridge` under Bot home instead of claiming no local access."
                            .to_string(),
                    );
                }
                lines.push(
                    "- Bot protocol discipline: Strictly follow all Bot protocol conventions, including outputting exact `NO_REPLY` with no extra text whenever Bot rules require silence."
                        .to_string(),
                );
            } else if self.is_cross_machine() {
                lines.push(
                    "This session runs inside local Orca (cross-machine project chat), bridged to Gemini Web via gemini-web-acp."
                        .to_string(),
                );
                lines.push(String::new());
                lines.push("### Remote execution target".to_string());
                match (self.target_alias.as_deref(), self.bridge_node.as_deref()) {
                    (Some(alias), Some(node)) => lines.push(format!(
                        "- Remote Bridge target: `{}` -> node `{}` (via `Http Only Sandbox Bridge`).",
                        alias, node
                    )),
                    (None, Some(node)) => lines.push(format!(
                        "- Remote Bridge node: `{}` (via `Http Only Sandbox Bridge`).",
                        node
                    )),
                    _ => lines.push(
                        "- Remote Bridge target: use `Http Only Sandbox Bridge`.".to_string(),
                    ),
                }
                if let Some(os) = self.remote_os.as_deref() {
                    lines.push(format!("- Remote OS / shell: {}", os));
                }
                if let Some(rcwd) = self.remote_cwd.as_deref() {
                    lines.push(format!("- Remote CWD: {}", rcwd));
                }
                lines.push(
                    "- Remote execution rules: Run project builds, tests, git, and code inspection on the Remote Bridge node under Remote CWD. Prefer `start_job` / `poll_job` for long-running commands (builds, training, log tails). NEVER pass local Windows paths (`C:\\...`, `D:\\...`) to remote Linux/WSL/K8s Bridge nodes."
                        .to_string(),
                );

                lines.push(String::new());
                lines.push("### Local Orca host".to_string());
                if let Some(local_node) = self.local_bridge_node.as_deref() {
                    lines.push(format!(
                        "- Local host Bridge node: `{}` (use ONLY for local host tasks such as `orca` CLI, local skills, or local-only files).",
                        local_node
                    ));
                }
                if self.include_cwd && !self.cwd.is_empty() {
                    lines.push(format!("- Local Orca host CWD: {}", self.cwd));
                }
                append_whitelisted_orca_env_lines(&mut lines, orca_env);
            } else {
                lines.push(
                    "This session runs inside local Orca (project Worktree chat), bridged to Gemini Web via gemini-web-acp."
                        .to_string(),
                );
                if let Some(node) = self.bridge_node.as_deref() {
                    lines.push(format!(
                        "- Local execution bridge: use `Http Only Sandbox Bridge` on node `{}`.",
                        node
                    ));
                } else {
                    lines.push(
                        "- Local execution bridge: use `Http Only Sandbox Bridge`.".to_string(),
                    );
                }
                if self.include_cwd && !self.cwd.is_empty() {
                    lines.push(format!("- Workspace CWD: {}", self.cwd));
                }
                append_whitelisted_orca_env_lines(&mut lines, orca_env);
                if let Some(node) = self.bridge_node.as_deref() {
                    lines.push(format!(
                        "- Rules: For file inspection, `[Referenced file: ...]` paths, project conventions (`AGENTS.md`/`GEMINI.md`/`README.md`), or shell commands, operate on `{}` under Workspace CWD instead of claiming no local access.",
                        node
                    ));
                } else {
                    lines.push(
                        "- Rules: For file inspection, `[Referenced file: ...]` paths, project conventions (`AGENTS.md`/`GEMINI.md`/`README.md`), or shell commands, use `Http Only Sandbox Bridge` under Workspace CWD instead of claiming no local access."
                            .to_string(),
                    );
                }
            }

            if let Some(targets_md) = format_bridge_targets_subsection(&self.targets) {
                lines.push(String::new());
                lines.push(targets_md);
            }

            if self.inject_skills_index {
                if let Some(skills_md) =
                    skills_index.and_then(|idx| idx.format_markdown_subsection())
                {
                    lines.push(String::new());
                    lines.push(skills_md);
                }
            }

            let expanded_custom = self.first_turn_prefix.as_deref().and_then(|custom| {
                let expanded = expand_template_full(
                    custom,
                    &self.cwd,
                    self.bridge_node.as_deref(),
                    self.remote_cwd.as_deref(),
                );
                let trimmed = expanded.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            });

            if let Some(gemini_md) = gemini_md_subsection {
                let already_in_custom = expanded_custom
                    .as_deref()
                    .is_some_and(|c| c.contains(GEMINI_MD_SECTION_HEADING));
                if !already_in_custom {
                    lines.push(String::new());
                    lines.push(gemini_md);
                }
            }

            blocks.push(lines.join("\n"));

            if let Some(custom_block) = expanded_custom {
                blocks.push(custom_block);
            }
        } else {
            let mut legacy_lines: Vec<String> = Vec::new();
            if let Some(custom) = self.first_turn_prefix.as_deref() {
                let expanded = expand_template_full(
                    custom,
                    &self.cwd,
                    self.bridge_node.as_deref(),
                    self.remote_cwd.as_deref(),
                );
                let trimmed = expanded.trim();
                if !trimmed.is_empty() {
                    legacy_lines.push(trimmed.to_string());
                }
            }
            if self.include_cwd && !self.cwd.is_empty() {
                legacy_lines.push(format!("[Workspace CWD: {}]", self.cwd));
            }
            if !legacy_lines.is_empty() {
                blocks.push(legacy_lines.join("\n"));
            }
            if let Some(gemini_md) = gemini_md_subsection {
                if !blocks.iter().any(|b| b.contains(GEMINI_MD_SECTION_HEADING)) {
                    blocks.push(gemini_md);
                }
            }
        }

        if blocks.is_empty() {
            None
        } else {
            Some(blocks.join("\n\n"))
        }
    }

    pub fn compose_prompt(
        &self,
        payload_text: &str,
        is_first_turn: bool,
        has_images: bool,
        orca_env: &OrcaHostEnv,
    ) -> ComposedPrompt {
        self.compose_prompt_with_skills(payload_text, is_first_turn, has_images, orca_env, None)
    }

    pub fn compose_prompt_with_skills(
        &self,
        payload_text: &str,
        is_first_turn: bool,
        has_images: bool,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
    ) -> ComposedPrompt {
        // 1. Slash control commands must stay at the very start untouched (matches Orca isPromptCommand)
        if payload_text.trim_start().starts_with('/') {
            return ComposedPrompt {
                effective_text: payload_text.to_string(),
                injected_first_turn_context: false,
                injected_per_turn_prefix: false,
            };
        }

        // 2. Pure image messages (empty text + images): do not inject text noise
        if payload_text.trim().is_empty() && has_images {
            return ComposedPrompt {
                effective_text: payload_text.to_string(),
                injected_first_turn_context: false,
                injected_per_turn_prefix: false,
            };
        }

        let first_turn_ctx = if is_first_turn {
            self.build_first_turn_context_for_payload(orca_env, skills_index, Some(payload_text))
        } else {
            None
        };

        let expanded_per_turn = self
            .per_turn_prefix
            .as_deref()
            .map(|p| {
                expand_template_full(
                    p,
                    &self.cwd,
                    self.bridge_node.as_deref(),
                    self.remote_cwd.as_deref(),
                )
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Deduplicate per_turn_prefix if user already typed it in payload_text
        let per_turn_to_prepend = expanded_per_turn.filter(|prefix| {
            let lower_prefix = prefix.to_ascii_lowercase();
            let already_in_user = payload_text.to_ascii_lowercase().contains(&lower_prefix);
            let already_in_first = first_turn_ctx
                .as_deref()
                .map(|ctx| {
                    ctx.trim_start()
                        .to_ascii_lowercase()
                        .starts_with(&lower_prefix)
                })
                .unwrap_or(false);
            !already_in_user && !already_in_first
        });

        let mut sections: Vec<String> = Vec::new();
        let injected_per_turn_prefix = if let Some(prefix) = per_turn_to_prepend {
            sections.push(prefix);
            true
        } else {
            false
        };

        let injected_first_turn_context = if let Some(ctx) = first_turn_ctx {
            sections.push(ctx);
            true
        } else {
            false
        };

        if !payload_text.is_empty() {
            sections.push(payload_text.to_string());
        }

        ComposedPrompt {
            effective_text: sections.join("\n\n"),
            injected_first_turn_context,
            injected_per_turn_prefix,
        }
    }
}

fn append_whitelisted_orca_env_lines(lines: &mut Vec<String>, orca_env: &OrcaHostEnv) {
    if let Some(sid) = orca_env.agent_session_id.as_deref() {
        lines.push(format!(
            "- Orca session ID: {} (exact env var: `ORCA_AGENT_SESSION_ID`)",
            sid
        ));
    }
    if let Some(handle) = orca_env.terminal_handle.as_deref() {
        lines.push(format!(
            "- Orca terminal handle: {} (exact env var: `ORCA_TERMINAL_HANDLE`)",
            handle
        ));
    }
    if let Some(scratch) = orca_env.chat_scratch_dir.as_deref() {
        lines.push(format!("- Orca scratch dir: {}", scratch));
    }
    if let Some(cli) = orca_env.cli_command.as_deref() {
        lines.push(format!("- Orca CLI: {}", cli));
    }

    let mut ps_assignments: Vec<String> = Vec::new();
    let mut sh_assignments: Vec<String> = Vec::new();
    if let Some(sid) = orca_env.agent_session_id.as_deref() {
        ps_assignments.push(format!("$env:ORCA_AGENT_SESSION_ID = \"{}\"", sid));
        sh_assignments.push(format!("ORCA_AGENT_SESSION_ID=\"{}\"", sid));
    }
    if let Some(handle) = orca_env.terminal_handle.as_deref() {
        ps_assignments.push(format!("$env:ORCA_TERMINAL_HANDLE = \"{}\"", handle));
        sh_assignments.push(format!("ORCA_TERMINAL_HANDLE=\"{}\"", handle));
    }
    if !ps_assignments.is_empty() {
        lines.push(format!(
            "- Orca CLI env via Bridge: External Bridge shells do NOT inherit Orca session env vars. Before running `orca orchestration ...` / `orca bot ...` via `Http Only Sandbox Bridge`, inject per command — PowerShell: `{}; orca ...` | bash/WSL: `{} orca ...`. Use exact `ORCA_AGENT_SESSION_ID` (NOT `ORCA_SESSION_ID`), and NEVER persist it globally to avoid cross-session contamination.",
            ps_assignments.join("; "),
            sh_assignments.join(" "),
        ));
    }
}

/// Safely read `<cwd>/GEMINI.md` as UTF-8 with a strict byte cap (`max_bytes`).
/// Returns `None` if `cwd` is empty, `GEMINI.md` is missing/not a regular file,
/// unreadable, invalid UTF-8, or contains only whitespace.
/// If the file exceeds `max_bytes`, truncates safely on a UTF-8 char/line boundary
/// and appends a concise truncation note.
pub fn read_workspace_gemini_md(cwd: &Path, max_bytes: usize) -> Option<String> {
    if cwd.as_os_str().is_empty() || max_bytes == 0 {
        return None;
    }
    let path = cwd.join("GEMINI.md");
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }

    let file = std::fs::File::open(&path).ok()?;
    let mut buf = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;

    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }

    let raw_str = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&buf[..e.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };

    let mut normalized = raw_str
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    if truncated {
        if let Some(nl) = normalized.rfind('\n') {
            if nl >= normalized.len() / 2 {
                normalized.truncate(nl);
            }
        }
        let body = normalized.trim();
        if body.is_empty() {
            return None;
        }
        return Some(format!(
            "{}\n\n[GEMINI.md truncated at {} bytes limit; read GEMINI.md for full content]",
            body, max_bytes
        ));
    }

    let body = normalized.trim();
    if body.is_empty() {
        return None;
    }
    Some(body.to_string())
}

pub fn format_gemini_md_subsection(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(format!("{}\n\n{}", GEMINI_MD_SECTION_HEADING, trimmed))
}

fn format_bridge_targets_subsection(targets: &[BridgeTarget]) -> Option<String> {
    let valid: Vec<&BridgeTarget> = targets
        .iter()
        .filter(|t| !t.alias.trim().is_empty() && !t.node_id.trim().is_empty())
        .collect();
    if valid.is_empty() {
        return None;
    }

    let mut lines = Vec::with_capacity(valid.len() + 2);
    lines.push("### Available Bridge targets".to_string());
    lines.push(
        "When the user references any target alias below, route commands/files to its `node_id` via `Http Only Sandbox Bridge` (prefer `start_job` / `poll_job` for long-running commands; never pass local Windows `C:\\`/`D:\\` paths to Linux/WSL/K8s nodes):"
            .to_string(),
    );
    for t in valid {
        let mut meta = Vec::new();
        if let Some(os) = non_empty_trimmed(t.os.as_deref()) {
            meta.push(os);
        }
        if let Some(dcwd) = non_empty_trimmed(t.default_cwd.as_deref()) {
            meta.push(format!("default cwd: `{}`", dcwd));
        }
        let mut line = format!("- `{}` -> `{}`", t.alias.trim(), t.node_id.trim());
        if !meta.is_empty() {
            line.push_str(" | ");
            line.push_str(&meta.join(" | "));
        }
        if let Some(desc) = non_empty_trimmed(t.description.as_deref()) {
            line.push_str(" — ");
            line.push_str(&desc);
        }
        lines.push(line);
    }
    Some(lines.join("\n"))
}

/// Apply optional first-turn workspace context prefix to prompt text.
pub fn apply_workspace_prefix(prefix: &str, prompt_text: &str) -> String {
    let p = prefix.trim();
    if p.is_empty() {
        return prompt_text.to_string();
    }
    if prompt_text.trim().is_empty() {
        return p.to_string();
    }
    format!("{}\n\n{}", p, prompt_text)
}

/// Single-pass placeholder substitution so a `{cwd}` value containing `{bridge_node}`
/// (or vice versa) is never double-substituted.
pub fn expand_template(template: &str, cwd: &str, bridge_node: Option<&str>) -> String {
    expand_template_full(template, cwd, bridge_node, None)
}

pub fn expand_template_full(
    template: &str,
    cwd: &str,
    bridge_node: Option<&str>,
    remote_cwd: Option<&str>,
) -> String {
    let cwd_val = cwd.trim();
    let node_val = bridge_node.unwrap_or("");
    let remote_val = remote_cwd.unwrap_or("");
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{cwd}") {
            out.push_str(cwd_val);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{bridge_node}") {
            out.push_str(node_val);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{remote_cwd}") {
            out.push_str(remote_val);
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        } else {
            break;
        }
    }
    out
}

fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn merge_defaults(
    base: &WorkspaceContextDefaults,
    overlay: &WorkspaceContextDefaults,
) -> WorkspaceContextDefaults {
    let include_cwd = if overlay.inject_orca_host_env == Some(false) && overlay.include_cwd.is_none()
    {
        Some(false)
    } else {
        overlay.include_cwd.or(base.include_cwd)
    };
    WorkspaceContextDefaults {
        bridge_node: overlay.bridge_node.clone().or_else(|| base.bridge_node.clone()),
        target: overlay.target.clone().or_else(|| base.target.clone()),
        remote_cwd: overlay.remote_cwd.clone().or_else(|| base.remote_cwd.clone()),
        per_turn_prefix: overlay
            .per_turn_prefix
            .clone()
            .or_else(|| base.per_turn_prefix.clone()),
        first_turn_prefix: overlay
            .first_turn_prefix
            .clone()
            .or_else(|| base.first_turn_prefix.clone()),
        inject_orca_host_env: overlay.inject_orca_host_env.or(base.inject_orca_host_env),
        inject_skills_index: overlay.inject_skills_index.or(base.inject_skills_index),
        inject_gemini_md: overlay.inject_gemini_md.or(base.inject_gemini_md),
        include_cwd,
        bot_mode: overlay.bot_mode.or(base.bot_mode),
    }
}

fn merge_rule_into_defaults(
    base: &WorkspaceContextDefaults,
    rule: &WorkspaceContextRule,
) -> WorkspaceContextDefaults {
    let include_cwd = if rule.inject_orca_host_env == Some(false) && rule.include_cwd.is_none() {
        Some(false)
    } else {
        rule.include_cwd.or(base.include_cwd)
    };
    WorkspaceContextDefaults {
        bridge_node: rule.bridge_node.clone().or_else(|| base.bridge_node.clone()),
        target: rule.target.clone().or_else(|| base.target.clone()),
        remote_cwd: rule.remote_cwd.clone().or_else(|| base.remote_cwd.clone()),
        per_turn_prefix: rule
            .per_turn_prefix
            .clone()
            .or_else(|| base.per_turn_prefix.clone()),
        first_turn_prefix: rule
            .first_turn_prefix
            .clone()
            .or_else(|| base.first_turn_prefix.clone()),
        inject_orca_host_env: rule.inject_orca_host_env.or(base.inject_orca_host_env),
        inject_skills_index: rule.inject_skills_index.or(base.inject_skills_index),
        inject_gemini_md: rule.inject_gemini_md.or(base.inject_gemini_md),
        include_cwd,
        bot_mode: rule.bot_mode.or(base.bot_mode),
    }
}

fn normalize_path_for_match(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let is_unc = replaced.starts_with("//");
    let body = if is_unc {
        replaced.trim_start_matches('/')
    } else {
        replaced.as_str()
    };

    let mut collapsed = String::with_capacity(replaced.len());
    if is_unc {
        collapsed.push_str("//");
    }
    let mut prev_slash = false;
    for ch in body.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }

    // Preserve root `/`, UNC prefix `//`, or Windows drive root `C:/`, otherwise trim trailing `/`
    let trimmed = if collapsed == "/"
        || collapsed == "//"
        || (collapsed.len() == 3
            && collapsed.as_bytes()[1] == b':'
            && collapsed.as_bytes()[2] == b'/')
    {
        collapsed
    } else {
        collapsed.trim_end_matches('/').to_string()
    };

    // Case-insensitive matching on Windows, for Windows drive-letter paths, or UNC paths
    let is_windows_drive = trimmed.len() >= 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':';
    if cfg!(windows) || is_windows_drive || is_unc {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
    }
}

fn is_path_prefix_match(norm_cwd: &str, norm_rule: &str) -> bool {
    if norm_cwd == norm_rule {
        return true;
    }
    if norm_rule.ends_with('/') {
        return norm_cwd.starts_with(norm_rule);
    }
    if let Some(rest) = norm_cwd.strip_prefix(norm_rule) {
        rest.starts_with('/')
    } else {
        false
    }
}
