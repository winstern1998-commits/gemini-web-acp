use crate::cdp::{CdpClient, CdpTarget};
use crate::cli::UsageArgs;
use crate::lock::{atomic_replace_file, FileLock};
use crate::selectors::SelectorsConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const GEMINI_USAGE_URL: &str = "https://gemini.google.com/usage";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageMetric {
    pub label: String,
    pub percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub fetched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_usage: Option<UsageMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_limit: Option<UsageMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<String>,
    pub source_url: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn usage_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("usage.json")
}

pub fn load_cached_usage(data_dir: &Path) -> Option<UsageSnapshot> {
    let path = usage_cache_path(data_dir);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_cached_usage(data_dir: &Path, snap: &UsageSnapshot) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "Failed to create data directory '{}': {}",
            data_dir.display(),
            e
        )
    })?;
    let path = usage_cache_path(data_dir);
    let json = serde_json::to_string_pretty(snap)
        .map_err(|e| format!("Failed to serialize usage.json: {}", e))?;
    let tmp = data_dir.join(format!("usage.{}.tmp", Uuid::new_v4()));
    std::fs::write(&tmp, json).map_err(|e| {
        format!(
            "Failed to write temp usage file '{}': {}",
            tmp.display(),
            e
        )
    })?;
    atomic_replace_file(&tmp, &path)?;
    Ok(path)
}

/// Parse visible text from `https://gemini.google.com/usage` (English or Chinese UI)
/// into a structured `UsageSnapshot`. Tolerates card line ordering differences
/// (e.g., percent before reset text or reset text before percent).
pub fn parse_usage_page_text(
    raw_text: &str,
    url: &str,
    fetched_at_ms: u64,
) -> Result<UsageSnapshot, String> {
    let lines: Vec<String> = raw_text
        .replace("\r\n", "\n")
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    if lines.is_empty() {
        return Err("Usage page text is empty".to_string());
    }

    // Narrow to the section starting at "Usage limits" / "用量限制" if present (skips left sidebar chat titles)
    let start_idx = lines
        .iter()
        .position(|l| is_usage_title_line(l))
        .unwrap_or(0);
    let slice = &lines[start_idx..];

    let plan = extract_plan_badge(slice);
    let current_usage = extract_usage_card(slice, CardKind::Current);
    let weekly_limit = extract_usage_card(slice, CardKind::Weekly);
    let extra_usage = extract_extra_usage(slice);

    if current_usage.is_none() && weekly_limit.is_none() {
        return Err("Could not locate Current usage or Weekly limit cards on Gemini usage page".to_string());
    }

    Ok(UsageSnapshot {
        fetched_at_ms,
        plan,
        current_usage,
        weekly_limit,
        extra_usage,
        source_url: if url.trim().is_empty() {
            GEMINI_USAGE_URL.to_string()
        } else {
            url.trim().to_string()
        },
        stale: false,
        error: None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardKind {
    Current,
    Weekly,
}

fn is_usage_title_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower == "usage limits"
        || lower == "usage"
        || line == "用量限制"
        || line == "使用量限制"
        || line == "用量"
}

fn is_current_header(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower == "current usage"
        || lower == "5-hour limit"
        || lower == "5h limit"
        || line == "当前用量"
        || line == "当前使用量"
        || line == "5 小时限额"
        || line == "5小时限额"
}

fn is_weekly_header(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower == "weekly limit"
        || lower == "weekly usage"
        || line == "每周限额"
        || line == "每周用量"
        || line == "周限额"
}

fn is_extra_usage_header(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower == "extra usage" || line == "额外用量" || line == "额外配额"
}

fn is_section_stop_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    is_current_header(line)
        || is_weekly_header(line)
        || is_extra_usage_header(line)
        || lower == "usage settings"
        || lower == "upgrade"
        || lower.starts_with("get 5x")
        || lower.starts_with("get more usage")
        || line == "用量设置"
        || line == "使用量设置"
        || line == "升级"
}

fn extract_plan_badge(slice: &[String]) -> Option<String> {
    let limit = slice.len().min(8);
    for line in &slice[..limit] {
        let upper = line.trim().to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "PRO" | "ULTRA" | "PLUS" | "FREE" | "AI PRO" | "AI ULTRA" | "ADVANCED" | "BUSINESS" | "ENTERPRISE"
        ) {
            return Some(upper);
        }
    }
    None
}

fn extract_usage_card(slice: &[String], kind: CardKind) -> Option<UsageMetric> {
    let header_idx = slice.iter().position(|l| match kind {
        CardKind::Current => is_current_header(l),
        CardKind::Weekly => is_weekly_header(l),
    })?;

    let label = slice[header_idx].clone();
    let mut percent: Option<u8> = None;
    let mut reset_text: Option<String> = None;

    for line in slice.iter().skip(header_idx + 1).take(10) {
        if is_section_stop_line(line) {
            break;
        }
        if percent.is_none() {
            if let Some(p) = extract_percent_from_line(line) {
                percent = Some(p);
            }
        }
        if reset_text.is_none() && is_reset_line(line) {
            reset_text = Some(line.clone());
        }
    }

    percent.map(|p| UsageMetric {
        label,
        percent: p,
        reset_text,
    })
}

fn extract_extra_usage(slice: &[String]) -> Option<String> {
    let idx = slice.iter().position(|l| is_extra_usage_header(l))?;
    for line in slice.iter().skip(idx + 1).take(4) {
        let lower = line.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "off" | "on" | "enabled" | "disabled"
        ) || matches!(
            line.as_str(),
            "关闭" | "开启" | "已关闭" | "已开启" | "未开启"
        ) {
            return Some(line.clone());
        }
    }
    None
}

fn extract_percent_from_line(line: &str) -> Option<u8> {
    let bytes = line.as_bytes();
    let pct_pos = bytes.iter().position(|&b| b == b'%')?;
    let before = &line[..pct_pos];
    let digits_rev: String = before
        .chars()
        .rev()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits_rev.is_empty() {
        return None;
    }
    let digits: String = digits_rev.chars().rev().collect();
    let val = digits.parse::<u16>().ok()?;
    Some(val.min(100) as u8)
}

fn is_reset_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("resets ")
        || lower.starts_with("reset ")
        || line.contains("重置")
        || line.contains("刷新时间")
}

fn is_auth_redirect(url: &str, body_text: &str, selectors: &SelectorsConfig) -> Option<String> {
    let lower_url = url.to_ascii_lowercase();
    for pat in &selectors.auth_url_patterns {
        if lower_url.contains(&pat.to_ascii_lowercase()) {
            return Some(format!("401: Redirected to authentication URL ({})", pat));
        }
    }
    let lower_body = body_text.to_ascii_lowercase();
    if !lower_body.contains("usage limits") && !body_text.contains("用量限制") {
        for marker in &selectors.auth_text_markers {
            if lower_body.contains(&marker.to_ascii_lowercase()) {
                return Some(format!("401: Sign-in or verification required ({})", marker));
            }
        }
    }
    None
}

fn fallback_stale_snapshot(data_dir: &Path, err_msg: String) -> (UsageSnapshot, bool) {
    if let Some(mut cached) = load_cached_usage(data_dir) {
        cached.stale = true;
        cached.error = Some(err_msg);
        (cached, true)
    } else {
        (
            UsageSnapshot {
                fetched_at_ms: now_ms(),
                plan: None,
                current_usage: None,
                weekly_limit: None,
                extra_usage: None,
                source_url: GEMINI_USAGE_URL.to_string(),
                stale: true,
                error: Some(err_msg),
            },
            false,
        )
    }
}

fn print_snapshot(snap: &UsageSnapshot, as_json: bool) -> Result<(), String> {
    if as_json {
        let out = serde_json::to_string_pretty(snap)
            .map_err(|e| format!("Failed to serialize usage snapshot: {}", e))?;
        println!("{}", out);
    } else {
        println!(
            "Gemini Web Usage{}",
            snap.plan
                .as_deref()
                .map(|p| format!(" [{}]", p))
                .unwrap_or_default()
        );
        if let Some(cur) = &snap.current_usage {
            println!(
                "  Current usage : {}%{}",
                cur.percent,
                cur.reset_text
                    .as_deref()
                    .map(|r| format!(" ({})", r))
                    .unwrap_or_default()
            );
        }
        if let Some(wk) = &snap.weekly_limit {
            println!(
                "  Weekly limit  : {}%{}",
                wk.percent,
                wk.reset_text
                    .as_deref()
                    .map(|r| format!(" ({})", r))
                    .unwrap_or_default()
            );
        }
        if let Some(extra) = &snap.extra_usage {
            println!("  Extra usage   : {}", extra);
        }
        if snap.stale {
            println!("  Status        : STALE");
        }
        if let Some(err) = &snap.error {
            println!("  Note          : {}", err);
        }
    }
    Ok(())
}

/// Run `gemini-web-acp usage [--json] [--cached]`.
/// NEVER auto-launches Chrome and NEVER registers the temporary usage tab in `managed-tabs.json`.
pub async fn run_usage(args: &UsageArgs) -> Result<(), String> {
    if args.cached {
        match load_cached_usage(&args.data_dir) {
            Some(snap) => {
                print_snapshot(&snap, args.json)?;
                return Ok(());
            }
            None => {
                let msg = format!(
                    "No cached usage snapshot at '{}'",
                    usage_cache_path(&args.data_dir).display()
                );
                let (snap, _) = fallback_stale_snapshot(&args.data_dir, msg.clone());
                if args.json {
                    print_snapshot(&snap, true)?;
                }
                return Err(msg);
            }
        }
    }

    let lock_path = args.data_dir.join("usage.lock");
    let _lock = tokio::task::spawn_blocking(move || {
        FileLock::acquire(lock_path, Duration::from_secs(20))
    })
    .await
    .map_err(|e| format!("Usage lock join error: {}", e))??;

    let cdp = CdpClient::new(args.cdp_url.clone());
    if let Err(e) = cdp.version().await {
        let msg = format!("Chrome CDP unreachable at {}: {}", args.cdp_url, e);
        let (snap, had_cache) = fallback_stale_snapshot(&args.data_dir, msg.clone());
        print_snapshot(&snap, args.json)?;
        return if had_cache { Ok(()) } else { Err(msg) };
    }

    let selectors = SelectorsConfig::load(args.selectors_path.as_deref(), &args.data_dir)?.config;
    let target = match cdp.create_background_tab(GEMINI_USAGE_URL).await {
        Ok(target) => target,
        Err(e) => {
            let msg = format!("Failed to open temporary Gemini usage tab: {}", e);
            let (snap, had_cache) = fallback_stale_snapshot(&args.data_dir, msg.clone());
            print_snapshot(&snap, args.json)?;
            return if had_cache { Ok(()) } else { Err(msg) };
        }
    };

    let fetch_result = fetch_usage_from_tab(&cdp, &target, &selectors).await;
    // Always close the temporary tab unconditionally (even on error, auth redirect, or timeout!)
    let _ = cdp.close_tab_verified(&target.id).await;

    match fetch_result {
        Ok(snap) => {
            let _ = save_cached_usage(&args.data_dir, &snap);
            print_snapshot(&snap, args.json)?;
            Ok(())
        }
        Err(err_msg) => {
            let (snap, had_cache) = fallback_stale_snapshot(&args.data_dir, err_msg.clone());
            print_snapshot(&snap, args.json)?;
            if had_cache {
                Ok(())
            } else {
                Err(err_msg)
            }
        }
    }
}

async fn fetch_usage_from_tab(
    cdp: &CdpClient,
    target: &CdpTarget,
    selectors: &SelectorsConfig,
) -> Result<UsageSnapshot, String> {
    let mut conn = cdp.connect_to_resolved_target(target).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(18);
    let mut best_partial: Option<UsageSnapshot> = None;
    let mut complete_since: Option<tokio::time::Instant> = None;

    let eval_expr = r#"(() => ({
        url: location.href || '',
        readyState: document.readyState || 'loading',
        bodyText: (document.body && document.body.innerText) ? document.body.innerText : ''
    }))()"#;

    while tokio::time::Instant::now() < deadline {
        if let Ok(val) = conn.evaluate_json(eval_expr).await {
            let url = val.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let ready = val.get("readyState").and_then(|v| v.as_str()).unwrap_or("");
            let body_text = val.get("bodyText").and_then(|v| v.as_str()).unwrap_or("");

            if let Some(auth_err) = is_auth_redirect(url, body_text, selectors) {
                return Err(auth_err);
            }

            if let Ok(parsed) = parse_usage_page_text(body_text, url, now_ms()) {
                if parsed.current_usage.is_some() && parsed.weekly_limit.is_some() {
                    return Ok(parsed);
                }
                best_partial = Some(parsed);
            }

            if ready == "complete" {
                let since = *complete_since.get_or_insert_with(tokio::time::Instant::now);
                if best_partial.is_some() && since.elapsed() >= Duration::from_secs(3) {
                    return Ok(best_partial.unwrap());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    if let Some(partial) = best_partial {
        return Ok(partial);
    }

    Err("Timed out waiting for Gemini Web usage limits page to render".to_string())
}
