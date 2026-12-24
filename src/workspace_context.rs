use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextRule {
    pub path: String,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub include_cwd: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceContextsConfig {
    #[serde(default)]
    pub rules: Vec<WorkspaceContextRule>,
}

impl WorkspaceContextsConfig {
    /// Load optional workspace context rules.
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

        // Accept either `{ "rules": [...] }` or a bare JSON array `[...]`
        let cfg = if raw.trim_start().starts_with('[') {
            let rules: Vec<WorkspaceContextRule> = serde_json::from_str(&raw).map_err(|e| {
                format!(
                    "Failed to parse workspace contexts array '{}': {}",
                    path.display(),
                    e
                )
            })?;
            Self { rules }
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

    /// Find the longest-prefix (or exact) matching rule for `cwd`.
    pub fn match_rule(&self, cwd: &str) -> Option<&WorkspaceContextRule> {
        let norm_cwd = normalize_path_for_match(cwd);
        if norm_cwd.is_empty() {
            return None;
        }

        let mut best: Option<(usize, &WorkspaceContextRule)> = None;
        for rule in &self.rules {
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

    /// Build the formatted first-turn context prefix for `cwd`, or `None` if no rule matches
    /// or the matched rule produces empty context.
    pub fn build_prefix_for_cwd(&self, cwd: &str) -> Option<String> {
        let rule = self.match_rule(cwd)?;
        let mut sections: Vec<String> = Vec::new();
        if let Some(p) = rule.prefix.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(p.to_string());
        }
        if rule.include_cwd && !cwd.trim().is_empty() {
            sections.push(format!("[Workspace CWD: {}]", cwd.trim()));
        }
        if sections.is_empty() {
            None
        } else {
            Some(sections.join("\n"))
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

fn normalize_path_for_match(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_slash = false;
    for ch in replaced.chars() {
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

    // Preserve root `/` or Windows drive root `C:/`, otherwise trim trailing `/`
    let trimmed = if collapsed == "/"
        || (collapsed.len() == 3
            && collapsed.as_bytes()[1] == b':'
            && collapsed.as_bytes()[2] == b'/')
    {
        collapsed
    } else {
        collapsed.trim_end_matches('/').to_string()
    };

    // Case-insensitive matching on Windows or for Windows drive-letter paths
    let is_windows_drive =
        trimmed.len() >= 2 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':';
    if cfg!(windows) || is_windows_drive {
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
