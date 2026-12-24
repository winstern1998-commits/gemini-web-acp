use crate::skills_index::SkillsIndex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_PER_TURN_PREFIX: &str = "@Http Only Sandbox Bridge";

/// Strict allowlist of non-sensitive Orca host process environment variables.
/// NEVER reads arbitrary `std::env::vars()`, `ORCA_AGENT_SESSION_SPAWN_TOKEN`,
/// or any Project Settings secrets / API keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrcaHostEnv {
    pub agent_session_id: Option<String>,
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
            chat_scratch_dir: clean("ORCA_CHAT_SCRATCH_DIR"),
            cli_command: clean("ORCA_CLI_COMMAND"),
            structured_session,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextDefaults {
    #[serde(default)]
    pub bridge_node: Option<String>,
    #[serde(default)]
    pub per_turn_prefix: Option<String>,
    #[serde(default, alias = "prefix")]
    pub first_turn_prefix: Option<String>,
    #[serde(default)]
    pub inject_orca_host_env: Option<bool>,
    #[serde(default)]
    pub inject_skills_index: Option<bool>,
    #[serde(default)]
    pub include_cwd: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextRule {
    pub path: String,
    #[serde(default)]
    pub bridge_node: Option<String>,
    #[serde(default)]
    pub per_turn_prefix: Option<String>,
    #[serde(default, alias = "prefix")]
    pub first_turn_prefix: Option<String>,
    #[serde(default)]
    pub inject_orca_host_env: Option<bool>,
    #[serde(default)]
    pub inject_skills_index: Option<bool>,
    #[serde(default)]
    pub include_cwd: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextsConfig {
    #[serde(default)]
    pub default: Option<WorkspaceContextDefaults>,
    #[serde(default)]
    pub rules: Vec<WorkspaceContextRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspaceContext {
    pub cwd: String,
    pub bridge_node: Option<String>,
    pub per_turn_prefix: Option<String>,
    pub first_turn_prefix: Option<String>,
    pub inject_orca_host_env: bool,
    pub inject_skills_index: bool,
    pub include_cwd: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedPrompt {
    pub effective_text: String,
    pub injected_first_turn_context: bool,
    pub injected_per_turn_prefix: bool,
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

        // Accept either `{ "default": ..., "rules": [...] }` or a bare JSON array `[...]`
        let cfg = if raw.trim_start().starts_with('[') {
            let rules: Vec<WorkspaceContextRule> = serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Failed to parse workspace contexts array '{}': {}",
                    path.display(),
                    e
                )
            })?;
            Self {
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
                per_turn_prefix: resolved_prefix,
                first_turn_prefix: None,
                inject_orca_host_env: if clean_node.is_some() {
                    Some(true)
                } else {
                    None
                },
                inject_skills_index: None,
                include_cwd: if clean_node.is_some() {
                    Some(true)
                } else {
                    None
                },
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

        let bridge_node = non_empty_trimmed(acc.bridge_node.as_deref());
        let per_turn_prefix = non_empty_trimmed(acc.per_turn_prefix.as_deref());
        let first_turn_prefix = non_empty_trimmed(acc.first_turn_prefix.as_deref());
        let inject_orca_host_env = acc.inject_orca_host_env.unwrap_or(false);
        let inject_skills_index =
            inject_orca_host_env && acc.inject_skills_index.unwrap_or(true);
        let include_cwd = acc.include_cwd.unwrap_or(inject_orca_host_env);

        Some(ResolvedWorkspaceContext {
            cwd: cwd.trim().to_string(),
            bridge_node,
            per_turn_prefix,
            first_turn_prefix,
            inject_orca_host_env,
            inject_skills_index,
            include_cwd,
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

    /// Compose the effective prompt text with an optional pre-discovered `.agents/skills` index.
    pub fn compose_prompt_with_skills(
        &self,
        cwd: &str,
        payload_text: &str,
        is_first_turn: bool,
        has_images: bool,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
    ) -> ComposedPrompt {
        let Some(resolved) = self.resolve_for_cwd(cwd) else {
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
    pub fn build_first_turn_context(
        &self,
        orca_env: &OrcaHostEnv,
        skills_index: Option<&SkillsIndex>,
    ) -> Option<String> {
        let mut blocks: Vec<String> = Vec::new();

        if self.inject_orca_host_env {
            let mut lines: Vec<String> = Vec::new();
            lines.push("## Orca host environment".to_string());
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
            if let Some(sid) = orca_env.agent_session_id.as_deref() {
                lines.push(format!("- Orca session ID: {}", sid));
            }
            if let Some(scratch) = orca_env.chat_scratch_dir.as_deref() {
                lines.push(format!("- Orca scratch dir: {}", scratch));
            }
            if let Some(cli) = orca_env.cli_command.as_deref() {
                lines.push(format!("- Orca CLI: {}", cli));
            }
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
            if self.inject_skills_index {
                if let Some(skills_md) = skills_index.and_then(|idx| idx.format_markdown_subsection())
                {
                    lines.push(String::new());
                    lines.push(skills_md);
                }
            }
            blocks.push(lines.join("\n"));

            if let Some(custom) = self.first_turn_prefix.as_deref() {
                let expanded = expand_template(custom, &self.cwd, self.bridge_node.as_deref());
                let trimmed = expanded.trim();
                if !trimmed.is_empty() {
                    blocks.push(trimmed.to_string());
                }
            }
        } else {
            let mut legacy_lines: Vec<String> = Vec::new();
            if let Some(custom) = self.first_turn_prefix.as_deref() {
                let expanded = expand_template(custom, &self.cwd, self.bridge_node.as_deref());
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
            self.build_first_turn_context(orca_env, skills_index)
        } else {
            None
        };

        let expanded_per_turn = self
            .per_turn_prefix
            .as_deref()
            .map(|p| expand_template(p, &self.cwd, self.bridge_node.as_deref()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Deduplicate per_turn_prefix if user already typed it in payload_text
        let per_turn_to_prepend = expanded_per_turn.filter(|prefix| {
            let lower_prefix = prefix.to_ascii_lowercase();
            let already_in_user = payload_text.to_ascii_lowercase().contains(&lower_prefix);
            let already_in_first = first_turn_ctx
                .as_deref()
                .map(|ctx| ctx.trim_start().to_ascii_lowercase().starts_with(&lower_prefix))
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
    let cwd_val = cwd.trim();
    let node_val = bridge_node.unwrap_or("");
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{cwd}") {
            out.push_str(cwd_val);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{bridge_node}") {
            out.push_str(node_val);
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
        include_cwd,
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
        include_cwd,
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
