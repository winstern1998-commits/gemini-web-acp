use gemini_web_acp::gemini_web::{
    build_capture_dom_snapshot_expr, build_click_confirmation_button_expr,
    build_click_stop_button_expr, build_confirm_stop_cancel_dialog_expr,
    classify_stop_cancel_dialog_button, ConfirmationButtonAction, StopCancelDialogMatch,
    TurnBaseline,
};
use gemini_web_acp::selectors::SelectorsConfig;
use gemini_web_acp::state_machine::ConfirmationCard;

#[test]
fn embedded_and_defaulted_selectors_support_both_legacy_and_angular_thinking_doms() {
    let embedded = SelectorsConfig::embedded_default().expect("embedded selectors");
    let defaulted: SelectorsConfig = serde_json::from_str("{}").expect("defaulted selectors");

    for cfg in [&embedded, &defaulted] {
        // Fix #1: Legacy + newer Angular thinking selectors
        for req in [
            "[data-testid='spark-thinking-steps']",
            "spark-thinking-steps",
            ".spark-thinking-container",
        ] {
            assert!(
                cfg.thinking_container.iter().any(|s| s == req),
                "thinking_container missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-steps-header']",
            ".thinking-header",
        ] {
            assert!(
                cfg.thinking_heading.iter().any(|s| s == req),
                "thinking_heading missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-step']",
            ".steps-list .step-row",
            ".step-row",
        ] {
            assert!(
                cfg.thinking_steps.iter().any(|s| s == req),
                "thinking_steps missing {}",
                req
            );
        }
        for req in ["Complete", "Completed", "已完成", "完成"] {
            assert!(
                cfg.thinking_complete_markers.iter().any(|s| s == req),
                "thinking_complete_markers missing {}",
                req
            );
        }
        for req in [
            "[data-testid='spark-thinking-steps']",
            "spark-thinking-steps",
            ".spark-thinking-container",
        ] {
            assert!(
                cfg.response_exclude_selectors.iter().any(|s| s == req),
                "response_exclude_selectors missing {}",
                req
            );
        }

        // Fix #3: Legacy + newer Angular confirmation card selectors
        for req in [
            "section[data-test-id='confirmation-action-card']",
            "[data-test-id='gem-banner-description-slot']",
            "[data-testid='gem-banner-description-slot']",
            ".v2-body-content:has(.button-row)",
            ".v2-body-content:has(.button-group)",
        ] {
            assert!(
                cfg.confirmation_card_containers.iter().any(|s| s == req),
                "confirmation_card_containers missing {}",
                req
            );
        }
        for req in [
            "[data-test-id='confirmation-buttons-row']",
            ".button-row",
            ".button-group",
        ] {
            assert!(
                cfg.confirmation_buttons_rows.iter().any(|s| s == req),
                "confirmation_buttons_rows missing {}",
                req
            );
        }
        // Scoped response exclusions: include new card containers, NEVER bare .button-row/.v2-body-content
        for req in [
            "[data-test-id='gem-banner-description-slot']",
            ".v2-body-content:has(.button-row)",
            ".v2-body-content:has(.button-group)",
        ] {
            assert!(
                cfg.response_exclude_selectors.iter().any(|s| s == req),
                "response_exclude_selectors missing scoped card exclusion {}",
                req
            );
        }
        assert!(
            !cfg.response_exclude_selectors
                .iter()
                .any(|s| s == ".v2-body-content" || s == ".button-row" || s == ".button-group"),
            "response_exclude_selectors must not exclude unscoped prose/generic classes"
        );
    }
}

#[test]
fn snapshot_js_includes_angular_thinking_and_confirmation_fallbacks_even_with_stale_override() {
    // Simulate an older user selectors.json override that only knows legacy selectors
    let mut stale = SelectorsConfig::embedded_default().expect("embedded selectors");
    stale.thinking_container = vec!["[data-testid='spark-thinking-steps']".to_string()];
    stale.thinking_heading = vec!["[data-testid='spark-thinking-steps-header']".to_string()];
    stale.thinking_steps = vec!["[data-testid='spark-thinking-step']".to_string()];
    stale.thinking_complete_markers = vec!["Complete".to_string()];
    stale.response_exclude_selectors = vec!["[data-testid='spark-thinking-steps']".to_string()];
    stale.confirmation_card_containers =
        vec!["section[data-test-id='confirmation-action-card']".to_string()];

    let js = build_capture_dom_snapshot_expr(&stale, &TurnBaseline::default())
        .expect("snapshot expr");

    // Fix #1 fallbacks + mat-icon detection + .done + .step-text
    for needle in [
        "spark-thinking-steps",
        ".spark-thinking-container",
        ".thinking-header",
        "classList.contains('done')",
        ".steps-list .step-row",
        ".step-row",
        ".step-text",
        "已完成",
        "'build'",
        "'handyman'",
        "'construction'",
        "'extension'",
        "'check_circle'",
        "'check_circle_outline'",
        "'task_alt'",
        "TOOL_CALL",
        "[Tool] ",
    ] {
        assert!(
            js.contains(needle),
            "snapshot JS missing Fix #1 token: {}",
            needle
        );
    }

    // Fix #3 fallbacks for Angular MCP permission card
    for needle in [
        "[data-test-id='gem-banner-description-slot']",
        "[data-testid='gem-banner-description-slot']",
        ".v2-body-content:has(.button-row)",
        ".v2-body-content:has(.button-group)",
        "gem-button",
    ] {
        assert!(
            js.contains(needle),
            "snapshot JS missing Fix #3 token: {}",
            needle
        );
    }

    // Verify click_confirmation_button_expr also carries Fix #3 fallbacks for all 3 actions
    let card = ConfirmationCard::new(
        "Http Only Sandbox Bridge",
        "Let Gemini use write file?",
        "Allow once",
        "Don't allow",
        None,
        None,
    )
    .with_allow_always(Some("Always allow".to_string()), None);

    for action in [
        ConfirmationButtonAction::Confirm,
        ConfirmationButtonAction::AllowAlways,
        ConfirmationButtonAction::Cancel,
    ] {
        let click_js = build_click_confirmation_button_expr(&stale, &card, action)
            .expect("click confirmation expr");
        assert!(click_js.contains("[data-test-id='gem-banner-description-slot']"));
        assert!(click_js.contains(".v2-body-content:has(.button-row)"));
        assert!(click_js.contains("spark-thinking-steps"));
    }
}

#[test]
fn stop_cancel_dialog_classifier_handles_zh_and_en_confirm_vs_dismiss_and_delete_guards() {
    // Chinese cancel-response modal
    let zh_dialog = "要取消生成回答吗？ 不要 是，取消";
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "是，取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "是, 取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "确认取消"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "停止生成"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "不要"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(zh_dialog, "继续生成"),
        StopCancelDialogMatch::RejectedButton
    );

    // English cancel-response / stop-generating modal
    let en_dialog = "Cancel response? Keep going Yes, cancel";
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Yes, cancel"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Cancel response"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Stop generating?", "Stop generating"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Stop generating?", "Stop"),
        StopCancelDialogMatch::ConfirmCancel
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "No"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "No, keep going"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button(en_dialog, "Keep going"),
        StopCancelDialogMatch::RejectedButton
    );

    // Strict guard against delete / destructive dialogs (Chinese & English)
    assert_eq!(
        classify_stop_cancel_dialog_button("Delete chat? This will permanently remove it.", "Delete"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("要删除此对话吗？ 取消 删除", "删除"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("要删除此对话吗？ 取消 删除", "是，取消"),
        StopCancelDialogMatch::IgnoredDialog
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Confirm action", "Delete"),
        StopCancelDialogMatch::RejectedButton
    );
    assert_eq!(
        classify_stop_cancel_dialog_button("Confirm action", "删除"),
        StopCancelDialogMatch::RejectedButton
    );

    // Unrelated modal with bare "Stop" without stop-generating context should NOT trigger
    assert_eq!(
        classify_stop_cancel_dialog_button("Notification settings", "Stop"),
        StopCancelDialogMatch::NotMatched
    );
}

#[test]
fn stop_button_and_confirm_dialog_js_expressions_contain_required_selectors_and_guards() {
    let cfg = SelectorsConfig::embedded_default().expect("embedded selectors");
    let stop_js = build_click_stop_button_expr(&cfg).expect("stop expr");
    assert!(stop_js.contains("stop_button"));

    let confirm_js = build_confirm_stop_cancel_dialog_expr();
    for needle in [
        "[role='dialog']",
        "[role='alertdialog']",
        "mat-dialog-container",
        ".mdc-dialog--open",
        "是,取消",
        "yes,cancel",
        "cancel response",
        "stop generating",
        "不要",
        "keep going",
        "删除",
        "delete",
    ] {
        assert!(
            confirm_js.contains(needle),
            "stop cancel confirm JS missing: {}",
            needle
        );
    }
}
