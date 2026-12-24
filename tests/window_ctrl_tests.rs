use gemini_web_acp::window_ctrl::{
    clamp_rect_to_work_area, compute_offscreen_rect, is_rect_on_screen, load_window_state,
    matches_dedicated_browser_cmdline, save_window_state, SavedWindowRect, WindowState, WorkArea,
};
use std::path::Path;
use tempfile::TempDir;

#[test]
fn matches_only_dedicated_chrome_main_browser_process() {
    let profile = Path::new(r"C:\Users\Lee\AppData\Local\gemini-web-acp\chrome-profile");

    // 1. Dedicated Chrome on port 9223 + profile -> MATCH
    let dedicated = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9223 --user-data-dir=C:\Users\Lee\AppData\Local\gemini-web-acp\chrome-profile --no-first-run https://gemini.google.com/app"#;
    assert!(matches_dedicated_browser_cmdline(dedicated, 9223, profile));

    // 2. Quoted profile path -> MATCH even if port differs
    let quoted_profile = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --user-data-dir="C:\Users\Lee\AppData\Local\gemini-web-acp\chrome-profile" https://gemini.google.com/app"#;
    assert!(matches_dedicated_browser_cmdline(quoted_profile, 9222, profile));

    // 3. Renderer/GPU child process of dedicated Chrome -> REJECT
    let child_proc = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --type=renderer --remote-debugging-port=9223 --user-data-dir=C:\Users\Lee\AppData\Local\gemini-web-acp\chrome-profile"#;
    assert!(!matches_dedicated_browser_cmdline(child_proc, 9223, profile));

    // 4. User's personal Chrome -> REJECT
    let personal = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --startup-foreground-launch --flag-switches-begin --flag-switches-end"#;
    assert!(!matches_dedicated_browser_cmdline(personal, 9223, profile));

    // 5. Other custom-profile Chrome -> REJECT
    let other_gemini = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --user-data-dir="C:\Users\Lee\AppData\Local\Google\Chrome-Gemini" https://gemini.google.com/app"#;
    assert!(!matches_dedicated_browser_cmdline(other_gemini, 9223, profile));

    // 6. Port prefix collision (922 must NOT match 9223) -> REJECT
    let other_port = r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9223 --user-data-dir=C:\Temp\other"#;
    assert!(!matches_dedicated_browser_cmdline(other_port, 922, profile));
}

#[test]
fn clamps_restored_rect_into_primary_work_area() {
    let work = WorkArea {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    // Off-screen right rect is clamped neatly inside monitor
    let off = SavedWindowRect {
        x: 4000,
        y: -200,
        width: 1280,
        height: 900,
    };
    let clamped = clamp_rect_to_work_area(off, work);
    assert_eq!(
        clamped,
        SavedWindowRect {
            x: 640,
            y: 0,
            width: 1280,
            height: 900
        }
    );

    // Oversized rect shrinks to work area
    let huge = SavedWindowRect {
        x: 50,
        y: 50,
        width: 3000,
        height: 2000,
    };
    let clamped_huge = clamp_rect_to_work_area(huge, work);
    assert_eq!(
        clamped_huge,
        SavedWindowRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040
        }
    );
}

#[test]
fn offscreen_rect_avoids_minimized_sentinel_and_preserves_size() {
    let virtual_screen = WorkArea {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };
    let current = SavedWindowRect {
        x: 100,
        y: 60,
        width: 1280,
        height: 900,
    };
    assert!(is_rect_on_screen(current, virtual_screen));

    let off = compute_offscreen_rect(current, virtual_screen);
    assert!(off.x >= virtual_screen.right + 200);
    assert!(off.x > -30000);
    assert_eq!(off.width, 1280);
    assert_eq!(off.height, 900);
    assert!(!is_rect_on_screen(off, virtual_screen));

    // Minimized sentinel (-32000) is never treated as on-screen
    let minimized = SavedWindowRect {
        x: -32000,
        y: -32000,
        width: 160,
        height: 28,
    };
    assert!(!is_rect_on_screen(minimized, virtual_screen));
}

#[test]
fn persists_and_reloads_window_state_json() {
    let tmp = TempDir::new().unwrap();
    assert!(load_window_state(tmp.path()).is_none());

    let state = WindowState {
        rect: SavedWindowRect {
            x: 140,
            y: 90,
            width: 1360,
            height: 880,
        },
        hidden: true,
    };
    save_window_state(tmp.path(), &state).unwrap();
    let loaded = load_window_state(tmp.path()).expect("window state should load");
    assert_eq!(loaded, state);
}
