use gemini_web_acp::acp::extract_prompt_text;
use gemini_web_acp::cli::{parse_args, Command};
use gemini_web_acp::config::{
    resolve_cdp_url, save_persisted_cdp_url, DeliveryMode, ModelChoice, DEFAULT_CDP_URL,
};
use gemini_web_acp::gemini_web::is_conversation_url;
use gemini_web_acp::selectors::SelectorsConfig;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn parses_orca_launch_spec_flags_and_unknown_passthroughs() {
    let cmd = parse_args([
        "gemini-web-acp",
        "--acp",
        "--approval-mode",
        "default",
        "--cdp-url",
        "http://127.0.0.1:9333",
        "--delivery-mode",
        "final",
        "--default-model",
        "carbon",
        "--some-future-flag",
        "value",
        "--mock",
    ])
    .expect("parse args");

    match cmd {
        Command::Acp(a) => {
            assert_eq!(a.approval_mode.as_deref(), Some("default"));
            assert_eq!(a.cdp_url, "http://127.0.0.1:9333");
            assert_eq!(a.delivery_mode, DeliveryMode::Final);
            assert_eq!(a.default_model, ModelChoice::Carbon);
            assert!(a.mock);
        }
        other => panic!("expected Acp command, got {:?}", other),
    }
}

#[test]
fn parses_version_and_subcommands() {
    assert_eq!(
        parse_args(["gemini-web-acp", "--version"]).unwrap(),
        Command::Version
    );
    assert_eq!(
        parse_args(["gemini-web-acp", "-V"]).unwrap(),
        Command::Version
    );
    assert!(matches!(
        parse_args(["gemini-web-acp", "launch-chrome"]).unwrap(),
        Command::LaunchChrome(ref a) if !a.background
    ));
    assert!(matches!(
        parse_args(["gemini-web-acp", "launch-chrome", "--background"]).unwrap(),
        Command::LaunchChrome(ref a) if a.background
    ));
    assert!(matches!(
        parse_args(["gemini-web-acp", "hide-chrome"]).unwrap(),
        Command::HideChrome(_)
    ));
    assert!(matches!(
        parse_args(["gemini-web-acp", "show-chrome"]).unwrap(),
        Command::ShowChrome(_)
    ));
    assert!(matches!(
        parse_args(["gemini-web-acp", "doctor"]).unwrap(),
        Command::Doctor(_)
    ));
}

#[test]
fn loads_embedded_and_override_selectors() {
    let tmp = TempDir::new().unwrap();
    let loaded = SelectorsConfig::load(None, tmp.path()).expect("load embedded");
    assert_eq!(loaded.source, "embedded default");
    assert!(!loaded.config.prompt_input.is_empty());
    assert!(!loaded.config.auth_url_patterns.is_empty());
    assert!(loaded.config.model_aliases.contains_key("helium"));
    assert!(loaded.config.model_aliases.contains_key("neon"));
    assert!(loaded.config.model_aliases.contains_key("carbon"));

    let custom_path = tmp.path().join("selectors.json");
    std::fs::write(
        &custom_path,
        r##"{"prompt_input": ["#custom-input"], "send_button": ["#custom-send"]}"##,
    )
    .unwrap();
    let overridden = SelectorsConfig::load(None, tmp.path()).expect("load override");
    assert_eq!(overridden.config.prompt_input, vec!["#custom-input"]);
    assert_eq!(overridden.config.send_button, vec!["#custom-send"]);
}

#[test]
fn extracts_prompt_blocks_with_file_mentions_and_embedded_context() {
    let blocks = json!([
        { "type": "text", "text": "Review this file" },
        { "type": "resource_link", "name": "main.rs", "uri": "file:///D:/proj/src/main.rs" },
        {
            "type": "resource",
            "resource": {
                "uri": "file:///D:/proj/Cargo.toml",
                "mimeType": "text/plain",
                "text": "[package]\nname = \"demo\""
            }
        }
    ]);
    let text = extract_prompt_text(Some(&blocks));
    assert!(text.contains("Review this file"), "got:\n{}", text);
    assert!(
        text.contains("[Referenced file: D:/proj/src/main.rs]"),
        "got:\n{}",
        text
    );
    assert!(
        text.contains("--- Context: D:/proj/Cargo.toml ---"),
        "got:\n{}",
        text
    );
    assert!(
        text.contains("```toml\n[package]\nname = \"demo\"\n```"),
        "got:\n{}",
        text
    );
}

#[test]
fn detects_gemini_conversation_urls() {
    assert!(!is_conversation_url("https://gemini.google.com/app"));
    assert!(!is_conversation_url("https://gemini.google.com/app/"));
    assert!(!is_conversation_url("https://accounts.google.com/v3/signin"));
    assert!(is_conversation_url(
        "https://gemini.google.com/app/a1b2c3d4e5f6"
    ));
    assert!(is_conversation_url(
        "https://gemini.google.com/u/1/app/9876543210abcdef?hl=en"
    ));
}

#[test]
fn cdp_url_resolution_follows_priority_cli_env_config_default() {
    let tmp = TempDir::new().unwrap();

    // 4. Default when nothing set
    assert_eq!(resolve_cdp_url(None, None, tmp.path()), DEFAULT_CDP_URL);

    // 3. Persisted config.json beats default
    save_persisted_cdp_url(tmp.path(), "http://127.0.0.1:9223").unwrap();
    assert_eq!(
        resolve_cdp_url(None, None, tmp.path()),
        "http://127.0.0.1:9223"
    );

    // 2. Env var beats config.json
    assert_eq!(
        resolve_cdp_url(None, Some("http://127.0.0.1:9224"), tmp.path()),
        "http://127.0.0.1:9224"
    );

    // 1. CLI flag beats env var and config.json
    assert_eq!(
        resolve_cdp_url(
            Some("http://127.0.0.1:9225"),
            Some("http://127.0.0.1:9224"),
            tmp.path()
        ),
        "http://127.0.0.1:9225"
    );
}
