use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    load_persisted_config, save_persisted_binary_path, save_persisted_cdp_url, version_string,
};
use gemini_web_acp::usage::{
    load_cached_usage, parse_usage_page_text, save_cached_usage, UsageMetric, UsageSnapshot,
    GEMINI_USAGE_URL,
};
use gemini_web_acp::workspace_context::WorkspaceContextsConfig;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_gemini-web-acp");

#[test]
fn version_string_reports_v061_and_orca_compat() {
    assert_eq!(
        version_string(),
        format!("0.68.0 (gemini-web-acp {})", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn parses_usage_cli_flags() {
    let cmd = parse_args([
        "gemini-web-acp",
        "usage",
        "--json",
        "--cached",
        "--cdp-url",
        "http://127.0.0.1:9229",
    ])
    .unwrap();
    match cmd {
        Command::Usage(u) => {
            assert!(u.json);
            assert!(u.cached);
            assert_eq!(u.cdp_url, "http://127.0.0.1:9229");
        }
        other => panic!("expected Usage, got {:?}", other),
    }
}

#[test]
fn parses_english_live_usage_page_with_mixed_card_line_order() {
    // Exact structure captured from live https://gemini.google.com/usage
    let text = r#"
Gemini
New chat
Usage limits
PRO

Your plan's limits determine how much you can use Gemini over time.
Updated just now

Current usage
info
70% used
Resets at 6:59
Weekly limit
Resets on 29 Dec at 20:59
5% used
Get 5x more usage with AI Ultra
£79.99/month
Upgrade
Usage settings
Extra usage
Off
arrow_forward_ios
"#;

    let snap = parse_usage_page_text(text, GEMINI_USAGE_URL, 1_766_600_000_000).unwrap();
    assert_eq!(snap.plan.as_deref(), Some("PRO"));
    assert_eq!(
        snap.current_usage,
        Some(UsageMetric {
            label: "Current usage".to_string(),
            percent: 70,
            reset_text: Some("Resets at 6:59".to_string()),
        })
    );
    assert_eq!(
        snap.weekly_limit,
        Some(UsageMetric {
            label: "Weekly limit".to_string(),
            percent: 5,
            reset_text: Some("Resets on 29 Dec at 20:59".to_string()),
        })
    );
    assert_eq!(snap.extra_usage.as_deref(), Some("Off"));
    assert!(!snap.stale);
    assert!(snap.error.is_none());
}

#[test]
fn parses_chinese_usage_page_and_partial_card_fallback() {
    let zh = r#"
用量限制
PRO
当前用量
已用 42%
将于 14:30 重置
每周限额
12月29日 20:59 重置
已用 15%
额外用量
已关闭
"#;
    let snap = parse_usage_page_text(zh, GEMINI_USAGE_URL, 1000).unwrap();
    assert_eq!(snap.plan.as_deref(), Some("PRO"));
    assert_eq!(snap.current_usage.as_ref().unwrap().percent, 42);
    assert_eq!(
        snap.current_usage.as_ref().unwrap().reset_text.as_deref(),
        Some("将于 14:30 重置")
    );
    assert_eq!(snap.weekly_limit.as_ref().unwrap().percent, 15);
    assert_eq!(
        snap.weekly_limit.as_ref().unwrap().reset_text.as_deref(),
        Some("12月29日 20:59 重置")
    );
    assert_eq!(snap.extra_usage.as_deref(), Some("已关闭"));

    // Partial card fallback: only Current usage present
    let partial = "Usage limits\nCurrent usage\n18% used\nResets at 09:00\n";
    let p_snap = parse_usage_page_text(partial, GEMINI_USAGE_URL, 2000).unwrap();
    assert_eq!(p_snap.current_usage.as_ref().unwrap().percent, 18);
    assert!(p_snap.weekly_limit.is_none());

    // Empty / unrelated text returns Err
    assert!(parse_usage_page_text("Sign in to continue", GEMINI_USAGE_URL, 3000).is_err());
}

#[test]
fn usage_atomic_persistence_and_unreachable_cdp_returns_stale_cache() {
    let tmp = TempDir::new().unwrap();
    let snap = UsageSnapshot {
        fetched_at_ms: 1_766_600_123_000,
        plan: Some("PRO".to_string()),
        current_usage: Some(UsageMetric {
            label: "Current usage".to_string(),
            percent: 33,
            reset_text: Some("Resets at 12:00".to_string()),
        }),
        weekly_limit: Some(UsageMetric {
            label: "Weekly limit".to_string(),
            percent: 8,
            reset_text: Some("Resets on 29 Dec at 20:59".to_string()),
        }),
        extra_usage: Some("Off".to_string()),
        source_url: GEMINI_USAGE_URL.to_string(),
        stale: false,
        error: None,
    };
    save_cached_usage(tmp.path(), &snap).unwrap();
    assert_eq!(load_cached_usage(tmp.path()), Some(snap.clone()));

    // 1. `--cached --json` reads directly without touching Chrome
    let out_cached = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "usage",
            "--cached",
            "--json",
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .output()
        .expect("run usage --cached");
    assert!(out_cached.status.success());
    let parsed_cached: UsageSnapshot = serde_json::from_slice(&out_cached.stdout).unwrap();
    assert_eq!(parsed_cached, snap);

    // 2. Unreachable CDP port MUST NOT auto-launch Chrome; returns stale cached snapshot with error note
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let out_stale = StdCommand::new(BIN)
        .env_remove("GEMINI_WEB_ACP_CDP_URL")
        .args([
            "usage",
            "--json",
            "--cdp-url",
            &format!("http://127.0.0.1:{}", closed_port),
            "--data-dir",
            &tmp.path().to_string_lossy(),
        ])
        .output()
        .expect("run usage against closed port");
    assert!(out_stale.status.success());
    let parsed_stale: UsageSnapshot = serde_json::from_slice(&out_stale.stdout).unwrap();
    assert!(parsed_stale.stale);
    assert!(parsed_stale.error.is_some());
    assert_eq!(parsed_stale.current_usage.unwrap().percent, 33);
}

#[test]
fn save_persisted_binary_path_preserves_existing_config_fields() {
    let tmp = TempDir::new().unwrap();
    save_persisted_cdp_url(tmp.path(), "http://127.0.0.1:9223").unwrap();
    let fake_exe = PathBuf::from(r"D:\Other\projects\gemini-web-acp\target\release\gemini-web-acp.exe");
    save_persisted_binary_path(tmp.path(), &fake_exe).unwrap();

    let cfg = load_persisted_config(tmp.path()).unwrap();
    assert_eq!(cfg.cdp_url.as_deref(), Some("http://127.0.0.1:9223"));
    assert_eq!(
        cfg.binary_path.as_deref(),
        Some(r"D:\Other\projects\gemini-web-acp\target\release\gemini-web-acp.exe")
    );
}

#[test]
fn v05_minor_2_and_3_unknown_target_and_wildcard_precedence() {
    let cfg: WorkspaceContextsConfig = serde_json::from_str(
        r#"{
            "local_bridge_node": "local-win-host",
            "targets": [
                {
                    "alias": "gpu-box",
                    "node_id": "remote-gpu-01",
                    "os": "Linux",
                    "default_cwd": "/workspace"
                }
            ],
            "default": {
                "bridge_node": "local-win-host",
                "inject_orca_host_env": true
            },
            "rules": [
                {
                    "path": "*",
                    "bridge_node": "wildcard-fallback-node"
                },
                {
                    "path": "D:\\Projects\\unknown-target-repo",
                    "target": "does-not-exist"
                },
                {
                    "path": "D:\\Projects\\concrete-target-repo",
                    "target": "gpu-box"
                }
            ]
        }"#,
    )
    .unwrap();

    // Minor #2: unknown target alias must NOT set target_alias or falsely enter cross-machine mode
    let cfg_no_wc: WorkspaceContextsConfig = serde_json::from_str(
        r#"{
            "local_bridge_node": "local-win-host",
            "targets": [],
            "default": { "bridge_node": "local-win-host", "inject_orca_host_env": true },
            "rules": [
                { "path": "D:\\Projects\\bad", "target": "nonexistent" }
            ]
        }"#,
    )
    .unwrap();
    let res_unknown = cfg_no_wc.resolve_for_cwd(r"D:\Projects\bad\src").unwrap();
    assert_eq!(res_unknown.target_alias, None);
    assert_eq!(res_unknown.bridge_node.as_deref(), Some("local-win-host"));
    assert!(!res_unknown.is_cross_machine());

    // Minor #3: wildcard "*" rule's bridge_node must NOT shadow concrete path rule's `target` alias!
    let res_concrete = cfg
        .resolve_for_cwd(r"D:\Projects\concrete-target-repo\app")
        .unwrap();
    assert_eq!(res_concrete.target_alias.as_deref(), Some("gpu-box"));
    assert_eq!(res_concrete.bridge_node.as_deref(), Some("remote-gpu-01"));
    assert_eq!(res_concrete.remote_cwd.as_deref(), Some("/workspace"));
    assert!(res_concrete.is_cross_machine());

    // While an unmatched path still uses wildcard "*" rule's bridge_node
    let res_wild = cfg.resolve_for_cwd(r"D:\Unmatched\dir").unwrap();
    assert_eq!(
        res_wild.bridge_node.as_deref(),
        Some("wildcard-fallback-node")
    );
}
