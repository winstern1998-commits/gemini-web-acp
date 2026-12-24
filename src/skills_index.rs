use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_SKILLS: usize = 25;
pub const MAX_DESCRIPTION_CHARS: usize = 120;
const MAX_FRONTMATTER_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    Bot,
    Project,
    Global,
}

impl SkillScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkillScope::Bot => "bot",
            SkillScope::Project => "project",
            SkillScope::Global => "global",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: SkillScope,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillsIndex {
    pub entries: Vec<SkillEntry>,
    pub omitted_count: usize,
}

impl SkillsIndex {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn format_markdown_subsection(&self) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(self.entries.len() + 3);
        lines.push("### Local host skills index (`.agents/skills`)".to_string());
        lines.push(
            "These `SKILL.md` paths live on the local host machine (not necessarily on remote Bridge nodes). Read on demand via Bridge on the local node or via `orca skills get <name>`:"
                .to_string(),
        );
        for entry in &self.entries {
            if entry.description.is_empty() {
                lines.push(format!(
                    "- `{}` ({}): (`{}`)",
                    entry.name,
                    entry.scope.as_str(),
                    entry.path.display()
                ));
            } else {
                lines.push(format!(
                    "- `{}` ({}): {} (`{}`)",
                    entry.name,
                    entry.scope.as_str(),
                    entry.description,
                    entry.path.display()
                ));
            }
        }
        if self.omitted_count > 0 {
            lines.push(format!("- (+{} more omitted)", self.omitted_count));
        }
        Some(lines.join("\n"))
    }
}

/// Resolve the standard user-global `~/.agents/skills` directory via `USERPROFILE` / `HOME`.
pub fn default_global_skills_dir() -> Option<PathBuf> {
    let home = std::env::var("USERPROFILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })?;
    Some(PathBuf::from(home).join(".agents").join("skills"))
}

/// Discover skills from standard `.agents/skills` locations:
/// 1. `<cwd>/.agents/skills/*/SKILL.md` (project-level)
/// 2. `~/.agents/skills/*/SKILL.md` (global-level)
pub fn discover_skills(cwd: Option<&Path>, max_skills: usize) -> SkillsIndex {
    discover_skills_with_bot(cwd, false, max_skills)
}

/// Discover skills, optionally including `<cwd>/skills/*/SKILL.md` for Orca Bot workspaces.
/// Precedence: Bot (`<cwd>/skills`) > Project (`<cwd>/.agents/skills`) > Global (`~/.agents/skills`).
pub fn discover_skills_with_bot(
    cwd: Option<&Path>,
    include_bot_skills: bool,
    max_skills: usize,
) -> SkillsIndex {
    let valid_cwd = cwd.filter(|p| !p.as_os_str().is_empty());
    let bot_root = if include_bot_skills {
        valid_cwd.map(|p| p.join("skills"))
    } else {
        None
    };
    let project_root = valid_cwd.map(|p| p.join(".agents").join("skills"));
    let global_root = default_global_skills_dir();
    discover_skills_in_roots_with_bot(
        bot_root.as_deref(),
        project_root.as_deref(),
        global_root.as_deref(),
        max_skills,
    )
}

/// Deterministic, hermetic discovery against explicit project and global `.agents/skills` roots.
pub fn discover_skills_in_roots(
    project_skills_dir: Option<&Path>,
    global_skills_dir: Option<&Path>,
    max_skills: usize,
) -> SkillsIndex {
    discover_skills_in_roots_with_bot(None, project_skills_dir, global_skills_dir, max_skills)
}

/// Deterministic, hermetic discovery against explicit Bot (`skills/`), Project (`.agents/skills/`),
/// and Global (`~/.agents/skills/`) roots.
pub fn discover_skills_in_roots_with_bot(
    bot_skills_dir: Option<&Path>,
    project_skills_dir: Option<&Path>,
    global_skills_dir: Option<&Path>,
    max_skills: usize,
) -> SkillsIndex {
    let mut bot_entries = bot_skills_dir
        .map(|d| scan_skills_dir(d, SkillScope::Bot))
        .unwrap_or_default();
    let mut project_entries = project_skills_dir
        .map(|d| scan_skills_dir(d, SkillScope::Project))
        .unwrap_or_default();
    let mut global_entries = global_skills_dir
        .map(|d| scan_skills_dir(d, SkillScope::Global))
        .unwrap_or_default();

    sort_entries(&mut bot_entries);
    sort_entries(&mut project_entries);
    sort_entries(&mut global_entries);

    let mut seen: HashSet<String> = HashSet::new();
    let mut combined: Vec<SkillEntry> = Vec::new();

    for entry in bot_entries
        .into_iter()
        .chain(project_entries.into_iter())
        .chain(global_entries.into_iter())
    {
        let key = entry.name.to_ascii_lowercase();
        if seen.insert(key) {
            combined.push(entry);
        }
    }

    let cap = max_skills;
    if combined.len() > cap {
        let omitted_count = combined.len() - cap;
        combined.truncate(cap);
        SkillsIndex {
            entries: combined,
            omitted_count,
        }
    } else {
        SkillsIndex {
            entries: combined,
            omitted_count: 0,
        }
    }
}

fn sort_entries(entries: &mut [SkillEntry]) {
    entries.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn scan_skills_dir(skills_dir: &Path, scope: SkillScope) -> Vec<SkillEntry> {
    let Ok(dir_meta) = fs::symlink_metadata(skills_dir) else {
        return Vec::new();
    };
    if is_symlink_or_reparse(&dir_meta) || !dir_meta.is_dir() {
        return Vec::new();
    }

    let Ok(read_dir) = fs::read_dir(skills_dir) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let child_path = entry.path();
        let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        if is_symlink_or_reparse(&child_meta) || !child_meta.is_dir() {
            continue;
        }

        let Some(folder_name) = child_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let skill_md = child_path.join("SKILL.md");
        let Ok(file_meta) = fs::symlink_metadata(&skill_md) else {
            continue;
        };
        if is_symlink_or_reparse(&file_meta) || !file_meta.is_file() {
            continue;
        }

        if let Some((name, description)) = read_skill_frontmatter(&skill_md, folder_name) {
            let abs_path = make_absolute_path(&skill_md);
            out.push(SkillEntry {
                name,
                description,
                path: abs_path,
                scope,
            });
        }
    }

    out
}

fn make_absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Read ONLY the leading YAML frontmatter (`---` ... `---`) from `SKILL.md`,
/// stopping immediately at the closing delimiter without ever reading the file body.
/// Strictly capped at `MAX_FRONTMATTER_BYTES + 1` bytes via `Read::take` even for single-line files.
fn read_skill_frontmatter(path: &Path, fallback_name: &str) -> Option<(String, String)> {
    let file = File::open(path).ok()?;
    let limited = file.take((MAX_FRONTMATTER_BYTES + 1) as u64);
    let mut reader = BufReader::new(limited);
    let mut bytes_read = 0usize;
    let mut buf = Vec::new();

    // First line must be `---` (after optional UTF-8 BOM)
    let first_n = reader.read_until(b'\n', &mut buf).ok()?;
    if first_n == 0 {
        return None;
    }
    bytes_read += first_n;
    let first_line = std::str::from_utf8(&buf).ok()?;
    let first_trimmed = first_line.trim_start_matches('\u{feff}').trim();
    if first_trimmed != "---" {
        return None;
    }

    let mut fm_lines: Vec<String> = Vec::new();
    let mut closed = false;
    while bytes_read < MAX_FRONTMATTER_BYTES {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        bytes_read += n;
        let line = std::str::from_utf8(&buf).ok()?;
        let stripped = line.trim_end_matches(&['\r', '\n'][..]);
        let trimmed = stripped.trim();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        fm_lines.push(stripped.to_string());
    }

    if !closed {
        return None;
    }

    let (parsed_name, parsed_desc) = parse_frontmatter_lines(&fm_lines);
    let name = parsed_name
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let description = normalize_and_truncate_description(&parsed_desc.unwrap_or_default());
    Some((name, description))
}

/// Minimal, safe YAML frontmatter extractor for `name` and `description`.
/// Supports plain scalars, single/double-quoted scalars, and folded/literal block scalars (`>`, `>-`, `|`, `|-`, etc.).
pub fn parse_frontmatter_lines(lines: &[String]) -> (Option<String>, Option<String>) {
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;

    let mut i = 0usize;
    while i < lines.len() {
        let raw_line = &lines[i];
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        // Only consider top-level keys (zero leading indentation)
        if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
            i += 1;
            continue;
        }

        let Some((key_raw, val_raw)) = raw_line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key_raw.trim().to_ascii_lowercase();
        let val = val_raw.trim();

        match key.as_str() {
            "name" => {
                let parsed = parse_yaml_scalar(val, lines, &mut i);
                if !parsed.is_empty() {
                    name = Some(parsed);
                }
            }
            "description" => {
                let parsed = parse_yaml_scalar(val, lines, &mut i);
                if !parsed.is_empty() {
                    description = Some(parsed);
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    (name, description)
}

fn parse_yaml_scalar(val: &str, lines: &[String], idx: &mut usize) -> String {
    // Block scalar indicator: `>`, `>-`, `>+`, `|`, `|-`, `|+` (optionally with indent digit)
    if is_block_scalar_header(val) {
        let mut parts = Vec::new();
        *idx += 1;
        while *idx < lines.len() {
            let line = &lines[*idx];
            if line.trim().is_empty() {
                *idx += 1;
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                parts.push(line.trim().to_string());
                *idx += 1;
            } else {
                break;
            }
        }
        return parts.join(" ");
    }

    // Empty value on the key line might be followed by indented plain lines
    if val.is_empty() {
        let mut parts = Vec::new();
        *idx += 1;
        while *idx < lines.len() {
            let line = &lines[*idx];
            if line.trim().is_empty() {
                *idx += 1;
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                parts.push(line.trim().to_string());
                *idx += 1;
            } else {
                break;
            }
        }
        return unquote_yaml_scalar(&parts.join(" "));
    }

    // Single- or multi-line quoted scalar
    if val.starts_with('"') {
        let mut combined = val.to_string();
        *idx += 1;
        while !is_closed_double_quoted(&combined) && *idx < lines.len() {
            let next = lines[*idx].trim();
            if !next.is_empty() {
                combined.push(' ');
                combined.push_str(next);
            }
            *idx += 1;
        }
        return unquote_yaml_scalar(&combined);
    }

    if val.starts_with('\'') {
        let mut combined = val.to_string();
        *idx += 1;
        while !is_closed_single_quoted(&combined) && *idx < lines.len() {
            let next = lines[*idx].trim();
            if !next.is_empty() {
                combined.push(' ');
                combined.push_str(next);
            }
            *idx += 1;
        }
        return unquote_yaml_scalar(&combined);
    }

    // Plain scalar (may continue on subsequent indented lines)
    let mut parts = vec![val.to_string()];
    *idx += 1;
    while *idx < lines.len() {
        let line = &lines[*idx];
        if line.starts_with(' ') || line.starts_with('\t') {
            let t = line.trim();
            if !t.is_empty() {
                parts.push(t.to_string());
            }
            *idx += 1;
        } else {
            break;
        }
    }
    parts.join(" ")
}

fn is_block_scalar_header(val: &str) -> bool {
    let mut chars = val.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '>' && first != '|' {
        return false;
    }
    chars.all(|c| matches!(c, '-' | '+' | '0'..='9'))
}

fn is_closed_double_quoted(s: &str) -> bool {
    if s.len() < 2 || !s.starts_with('"') || !s.ends_with('"') {
        return false;
    }
    // Count trailing backslashes before final quote
    let before_last = &s[1..s.len() - 1];
    let backslashes = before_last.chars().rev().take_while(|&c| c == '\\').count();
    backslashes % 2 == 0
}

fn is_closed_single_quoted(s: &str) -> bool {
    if s.len() < 2 || !s.starts_with('\'') || !s.ends_with('\'') {
        return false;
    }
    let inner = &s[1..s.len() - 1];
    let trailing = inner.chars().rev().take_while(|&c| c == '\'').count();
    trailing % 2 == 0
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') | Some('r') | Some('t') => out.push(' '),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out.trim().to_string();
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner.replace("''", "'").trim().to_string();
    }
    trimmed.to_string()
}

/// Collapse all whitespace/newlines into single spaces and truncate safely on UTF-8 char boundaries
/// to at most `MAX_DESCRIPTION_CHARS` (120) characters with `...` suffix if truncated.
pub fn normalize_and_truncate_description(raw: &str) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = normalized.chars().count();
    if count <= MAX_DESCRIPTION_CHARS {
        return normalized;
    }
    let keep = MAX_DESCRIPTION_CHARS.saturating_sub(3);
    let prefix: String = normalized.chars().take(keep).collect();
    format!("{}...", prefix.trim_end())
}
