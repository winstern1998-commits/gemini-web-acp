use crate::cdp::{parse_http_host_port, CdpClient, CdpTarget};
use crate::cli::ShowChromeArgs;
use crate::gemini_web::{extract_gemini_chat_id, is_valid_gemini_chat_id};
use crate::session::{load_sessions_readonly, SessionRecord};
use crate::sync_deletes::{query_orca_session_activity_ms, resolve_orca_db_path};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_WIN_X: i32 = 120;
pub const DEFAULT_WIN_Y: i32 = 80;
pub const DEFAULT_WIN_WIDTH: i32 = 1280;
pub const DEFAULT_WIN_HEIGHT: i32 = 900;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedWindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Default for SavedWindowRect {
    fn default() -> Self {
        Self {
            x: DEFAULT_WIN_X,
            y: DEFAULT_WIN_Y,
            width: DEFAULT_WIN_WIDTH,
            height: DEFAULT_WIN_HEIGHT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl WorkArea {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowState {
    pub rect: SavedWindowRect,
    #[serde(default)]
    pub hidden: bool,
}

pub fn window_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("window-state.json")
}

pub fn load_window_state(data_dir: &Path) -> Option<WindowState> {
    let raw = std::fs::read_to_string(window_state_path(data_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_window_state(data_dir: &Path, state: &WindowState) -> Result<PathBuf, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "Failed to create data directory '{}': {}",
            data_dir.display(),
            e
        )
    })?;
    let path = window_state_path(data_dir);
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| format!("Failed to serialize window-state.json: {}", e))?;
    std::fs::write(&path, json)
        .map_err(|e| format!("Failed to write '{}': {}", path.display(), e))?;
    Ok(path)
}

/// Clamp a saved window rectangle cleanly into a monitor work area.
pub fn clamp_rect_to_work_area(rect: SavedWindowRect, work: WorkArea) -> SavedWindowRect {
    let max_w = work.width().max(400);
    let max_h = work.height().max(300);
    let width = if rect.width <= 0 {
        DEFAULT_WIN_WIDTH.min(max_w)
    } else {
        rect.width.clamp(400.min(max_w), max_w)
    };
    let height = if rect.height <= 0 {
        DEFAULT_WIN_HEIGHT.min(max_h)
    } else {
        rect.height.clamp(300.min(max_h), max_h)
    };
    let max_x = (work.right - width).max(work.left);
    let max_y = (work.bottom - height).max(work.top);
    let x = rect.x.clamp(work.left, max_x);
    let y = rect.y.clamp(work.top, max_y);
    SavedWindowRect {
        x,
        y,
        width,
        height,
    }
}

/// Compute a safe off-screen position outside virtual desktop bounds,
/// avoiding Windows' `-32000` minimized sentinel while preserving full desktop dimensions.
pub fn compute_offscreen_rect(
    current: SavedWindowRect,
    virtual_screen: WorkArea,
) -> SavedWindowRect {
    let width = if current.width >= 800 {
        current.width.min(1920)
    } else {
        DEFAULT_WIN_WIDTH
    };
    let height = if current.height >= 600 {
        current.height.min(1200)
    } else {
        DEFAULT_WIN_HEIGHT
    };
    let x = virtual_screen.right + 200;
    let y = virtual_screen.top.max(0);
    SavedWindowRect {
        x,
        y,
        width,
        height,
    }
}

/// Return true if `rect` intersects the visible virtual desktop and is not minimized.
/// Note: Windows reports minimized windows at `-32000` (100% DPI) or `-16000` (200% DPI).
pub fn is_rect_on_screen(rect: SavedWindowRect, virtual_screen: WorkArea) -> bool {
    if rect.x <= -15000 || rect.y <= -15000 || rect.width < 200 || rect.height < 150 {
        return false;
    }
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    right > virtual_screen.left
        && rect.x < virtual_screen.right
        && bottom > virtual_screen.top
        && rect.y < virtual_screen.bottom
}

/// Strictly match ONLY the dedicated gemini-web-acp Chrome/Edge main browser process.
/// Rejects child processes (`--type=...`) and any personal browser instances.
pub fn matches_dedicated_browser_cmdline(cmdline: &str, port: u16, profile_dir: &Path) -> bool {
    let lower = cmdline.replace('\\', "/").to_ascii_lowercase();
    if lower.contains("--type=") {
        return false;
    }

    let port_needle = format!("--remote-debugging-port={}", port);
    let port_matched = lower.match_indices(&port_needle).any(|(idx, _)| {
        let after = idx + port_needle.len();
        match lower.as_bytes().get(after) {
            None => true,
            Some(&b) => !b.is_ascii_digit(),
        }
    });

    if port_matched {
        return true;
    }

    let norm_profile = profile_dir
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if norm_profile.is_empty() {
        return false;
    }

    let prefix_unquoted = format!("--user-data-dir={}", norm_profile);
    let prefix_quoted = format!("--user-data-dir=\"{}\"", norm_profile);
    let has_profile = |needle: &str| {
        lower.match_indices(needle).any(|(idx, _)| {
            let after = idx + needle.len();
            match lower.as_bytes().get(after) {
                None => true,
                Some(b' ') | Some(b'\t') | Some(b'"') | Some(b'/') => true,
                _ => false,
            }
        })
    };

    has_profile(&prefix_quoted) || has_profile(&prefix_unquoted)
}

#[derive(Debug, Clone)]
pub struct WindowActionSummary {
    pub matched_pids: Vec<u32>,
    pub affected_windows: usize,
    pub target_rect: SavedWindowRect,
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::collections::HashSet;
    use std::process::Command as StdCommand;

    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_APPWINDOW: isize = 0x0004_0000;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNORMAL: i32 = 1;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    const HWND_TOP: isize = 0;
    const HWND_TOPMOST: isize = -1;
    const HWND_NOTOPMOST: isize = -2;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    const SWP_NOSENDCHANGING: u32 = 0x0400;
    const GW_OWNER: u32 = 4;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const SPI_GETWORKAREA: u32 = 0x0030;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            lp_enum_func: unsafe extern "system" fn(isize, isize) -> i32,
            l_param: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn GetClassNameW(hwnd: isize, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowTextLengthW(hwnd: isize) -> i32;
        fn GetWindow(hwnd: isize, u_cmd: u32) -> isize;
        fn IsIconic(hwnd: isize) -> i32;
        fn GetWindowRect(hwnd: isize, lp_rect: *mut WinRect) -> i32;
        fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
        fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            hwnd_insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn GetForegroundWindow() -> isize;
        fn BringWindowToTop(hwnd: isize) -> i32;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: i32) -> i32;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut WinRect,
            f_win_ini: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    unsafe fn force_foreground_window(hwnd: isize) {
        let fg = GetForegroundWindow();
        if fg == hwnd {
            return;
        }
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg != 0 {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let target_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());

        let mut attached_fg = false;
        let mut attached_target = false;
        if fg_tid != 0 && fg_tid != cur_tid {
            attached_fg = AttachThreadInput(cur_tid, fg_tid, 1) != 0;
        }
        if target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid {
            attached_target = AttachThreadInput(cur_tid, target_tid, 1) != 0;
        }

        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);

        if GetForegroundWindow() != hwnd {
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }

        if attached_target {
            AttachThreadInput(cur_tid, target_tid, 0);
        }
        if attached_fg {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
    }

    fn get_virtual_screen() -> WorkArea {
        unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1920);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1080);
            WorkArea {
                left,
                top,
                right: left + width,
                bottom: top + height,
            }
        }
    }

    fn get_primary_work_area() -> WorkArea {
        let mut r = WinRect::default();
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut WinRect, 0) };
        if ok != 0 && r.right > r.left && r.bottom > r.top {
            WorkArea {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }
        } else {
            WorkArea {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        }
    }

    fn find_dedicated_browser_pids(port: u16, profile_dir: &Path) -> Result<Vec<u32>, String> {
        let output = StdCommand::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='chrome.exe' OR Name='msedge.exe'\" | Select-Object ProcessId, CommandLine | ConvertTo-Json -Compress",
            ])
            .output()
            .map_err(|e| format!("Failed to query Chrome processes: {}", e))?;

        if !output.status.success() {
            return Err(format!(
                "PowerShell process query failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() || trimmed == "null" {
            return Ok(Vec::new());
        }

        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Failed to parse process list JSON: {}", e))?;

        let entries: Vec<&serde_json::Value> = match &val {
            serde_json::Value::Array(arr) => arr.iter().collect(),
            serde_json::Value::Object(_) => vec![&val],
            _ => Vec::new(),
        };

        let mut pids = Vec::new();
        for item in entries {
            let pid = item.get("ProcessId").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let cmd = item
                .get("CommandLine")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if pid > 0 && matches_dedicated_browser_cmdline(cmd, port, profile_dir) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    struct EnumContext {
        pids: HashSet<u32>,
        hwnds: Vec<isize>,
    }

    unsafe extern "system" fn enum_chrome_windows_cb(hwnd: isize, l_param: isize) -> i32 {
        let ctx = &mut *(l_param as *mut EnumContext);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid as *mut u32);
        if !ctx.pids.contains(&pid) {
            return 1;
        }
        // Only top-level unowned browser windows (not dropdowns/tooltips/popups)
        if GetWindow(hwnd, GW_OWNER) != 0 {
            return 1;
        }
        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if len <= 0 {
            return 1;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
        if class_name != "Chrome_WidgetWin_1" {
            return 1;
        }
        // Filter out Chrome's invisible 0x0 message-only helper Chrome_WidgetWin_1 windows
        let title_len = GetWindowTextLengthW(hwnd);
        let mut rect = WinRect::default();
        GetWindowRect(hwnd, &mut rect as *mut WinRect);
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        let iconic = IsIconic(hwnd) != 0;
        if title_len > 0 && (iconic || (w >= 200 && h >= 150)) {
            ctx.hwnds.push(hwnd);
        }
        1
    }

    fn find_target_hwnds(pids: &[u32]) -> Vec<isize> {
        let mut ctx = EnumContext {
            pids: pids.iter().copied().collect(),
            hwnds: Vec::new(),
        };
        unsafe {
            EnumWindows(
                enum_chrome_windows_cb,
                &mut ctx as *mut EnumContext as isize,
            );
        }
        ctx.hwnds
    }

    fn read_window_rect(hwnd: isize) -> SavedWindowRect {
        let mut r = WinRect::default();
        unsafe {
            GetWindowRect(hwnd, &mut r as *mut WinRect);
        }
        SavedWindowRect {
            x: r.left,
            y: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        }
    }

    pub fn hide_chrome_windows(cdp_url: &str, data_dir: &Path) -> Result<WindowActionSummary, String> {
        let (_, port) = parse_http_host_port(cdp_url)?;
        let profile_dir = data_dir.join("chrome-profile");
        let pids = find_dedicated_browser_pids(port, &profile_dir)?;
        if pids.is_empty() {
            return Err(format!(
                "No dedicated gemini-web-acp Chrome process found for port {} / profile '{}'.",
                port,
                profile_dir.display()
            ));
        }

        let hwnds = find_target_hwnds(&pids);
        if hwnds.is_empty() {
            return Err(format!(
                "Found dedicated Chrome PID(s) {:?}, but no top-level Chrome_WidgetWin_1 window was detected.",
                pids
            ));
        }

        let virtual_screen = get_virtual_screen();
        let existing_state = load_window_state(data_dir);
        let mut saved_onscreen_rect = existing_state
            .as_ref()
            .map(|s| s.rect)
            .unwrap_or_default();

        // Capture current on-screen rect of the first window if it is visibly on-screen (not minimized)
        let first_hwnd = hwnds[0];
        let first_iconic = unsafe { IsIconic(first_hwnd) != 0 };
        if !first_iconic {
            let cur_rect = read_window_rect(first_hwnd);
            if is_rect_on_screen(cur_rect, virtual_screen) {
                saved_onscreen_rect = cur_rect;
            }
        }

        let offscreen = compute_offscreen_rect(saved_onscreen_rect, virtual_screen);
        save_window_state(
            data_dir,
            &WindowState {
                rect: saved_onscreen_rect,
                hidden: true,
            },
        )?;

        for &hwnd in &hwnds {
            unsafe {
                // If minimized, restore without activating first so Windows clears iconic placement
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                ShowWindow(hwnd, SW_HIDE);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let new_ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
                let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOSENDCHANGING;
                SetWindowPos(
                    hwnd,
                    0,
                    offscreen.x,
                    offscreen.y,
                    offscreen.width,
                    offscreen.height,
                    flags,
                );
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                // Re-apply off-screen position after ShowWindow so Chromium cannot snap it back on-screen
                SetWindowPos(
                    hwnd,
                    0,
                    offscreen.x,
                    offscreen.y,
                    offscreen.width,
                    offscreen.height,
                    flags,
                );
            }
        }

        Ok(WindowActionSummary {
            matched_pids: pids,
            affected_windows: hwnds.len(),
            target_rect: offscreen,
        })
    }

    pub fn show_chrome_windows(cdp_url: &str, data_dir: &Path) -> Result<WindowActionSummary, String> {
        let (_, port) = parse_http_host_port(cdp_url)?;
        let profile_dir = data_dir.join("chrome-profile");
        let pids = find_dedicated_browser_pids(port, &profile_dir)?;
        if pids.is_empty() {
            return Err(format!(
                "No dedicated gemini-web-acp Chrome process found for port {} / profile '{}'.",
                port,
                profile_dir.display()
            ));
        }

        let hwnds = find_target_hwnds(&pids);
        if hwnds.is_empty() {
            return Err(format!(
                "Found dedicated Chrome PID(s) {:?}, but no top-level Chrome_WidgetWin_1 window was detected.",
                pids
            ));
        }

        let work_area = get_primary_work_area();
        let virtual_screen = get_virtual_screen();
        let existing_state = load_window_state(data_dir);
        let saved_rect = existing_state
            .as_ref()
            .map(|s| s.rect)
            .unwrap_or_default();
        let restored = clamp_rect_to_work_area(saved_rect, work_area);
        let mut final_rect = restored;
        let mut any_was_hidden = false;

        for (idx, &hwnd) in hwnds.iter().enumerate() {
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let is_hidden_style = (ex & WS_EX_TOOLWINDOW) != 0;
                let iconic = IsIconic(hwnd) != 0;
                let cur_rect = read_window_rect(hwnd);
                let on_screen = is_rect_on_screen(cur_rect, virtual_screen);

                if is_hidden_style || !on_screen {
                    any_was_hidden = true;
                    ShowWindow(hwnd, SW_HIDE);
                    let new_ex = (ex & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW;
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
                    SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        restored.x,
                        restored.y,
                        restored.width,
                        restored.height,
                        SWP_FRAMECHANGED,
                    );
                    ShowWindow(hwnd, if iconic { SW_RESTORE } else { SW_SHOWNORMAL });
                } else if iconic {
                    ShowWindow(hwnd, SW_RESTORE);
                    if idx == 0 {
                        final_rect = read_window_rect(hwnd);
                    }
                } else {
                    ShowWindow(hwnd, SW_SHOW);
                    if idx == 0 {
                        final_rect = cur_rect;
                    }
                }
                force_foreground_window(hwnd);
            }
        }

        if any_was_hidden || existing_state.as_ref().map(|s| s.hidden).unwrap_or(false) {
            let _ = save_window_state(
                data_dir,
                &WindowState {
                    rect: final_rect,
                    hidden: false,
                },
            );
        }

        Ok(WindowActionSummary {
            matched_pids: pids,
            affected_windows: hwnds.len(),
            target_rect: final_rect,
        })
    }
}

#[cfg(windows)]
pub fn hide_chrome_windows(cdp_url: &str, data_dir: &Path) -> Result<WindowActionSummary, String> {
    win32::hide_chrome_windows(cdp_url, data_dir)
}

#[cfg(windows)]
pub fn show_chrome_windows(cdp_url: &str, data_dir: &Path) -> Result<WindowActionSummary, String> {
    win32::show_chrome_windows(cdp_url, data_dir)
}

#[cfg(not(windows))]
pub fn hide_chrome_windows(_cdp_url: &str, _data_dir: &Path) -> Result<WindowActionSummary, String> {
    Err("hide-chrome is only supported on Windows".to_string())
}

#[cfg(not(windows))]
pub fn show_chrome_windows(_cdp_url: &str, _data_dir: &Path) -> Result<WindowActionSummary, String> {
    Err("show-chrome is only supported on Windows".to_string())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShowChromeTabAction {
    Activated,
    Opened,
    None,
    NotFound,
    NoConversationUrl,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShowChromeResult {
    pub ok: bool,
    pub window_shown: bool,
    pub matched_session_id: Option<String>,
    pub orca_session_id: Option<String>,
    pub conversation_url: Option<String>,
    pub tab_action: ShowChromeTabAction,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedShowTarget {
    Url {
        matched_session_id: Option<String>,
        orca_session_id: Option<String>,
        conversation_url: String,
        chat_id: Option<String>,
    },
    NoConversationUrl {
        matched_session_id: Option<String>,
        orca_session_id: Option<String>,
    },
    NotFound {
        query: String,
    },
    NoTarget,
}

/// Normalize a workspace `cwd` path for reliable cross-separator matching
/// (case-insensitive on Windows).
pub fn normalize_cwd_for_match(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        // Keep Windows drive root like `C:/`
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    #[cfg(windows)]
    {
        s = s.to_lowercase();
    }
    s
}

/// Normalize an explicit `--url` argument, accepting either a full URL or a bare Gemini chat ID.
pub fn normalize_explicit_show_url(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        (trimmed.to_string(), extract_gemini_chat_id(trimmed))
    } else if is_valid_gemini_chat_id(trimmed) {
        (
            format!("https://gemini.google.com/app/{}", trimmed),
            Some(trimmed.to_string()),
        )
    } else {
        (trimmed.to_string(), extract_gemini_chat_id(trimmed))
    }
}

fn has_non_empty_url(rec: &SessionRecord) -> bool {
    rec.conversation_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some()
}

/// Resolve the target Gemini Web conversation URL from CLI inputs and read-only `sessions.json`.
/// Priority:
/// 1. Explicit `--url` (full URL or bare chat ID)
/// 2. `--session <id>` (`orca_session_id` exact match first, then internal `session_id`)
/// 3. `--cwd <path>` fallback (most recently updated session with non-empty `conversation_url`)
pub fn resolve_show_target(
    sessions: &[SessionRecord],
    explicit_url: Option<&str>,
    session_id: Option<&str>,
    cwd: Option<&str>,
) -> ResolvedShowTarget {
    if let Some(raw_url) = explicit_url.map(str::trim).filter(|s| !s.is_empty()) {
        let (conversation_url, chat_id) = normalize_explicit_show_url(raw_url);
        return ResolvedShowTarget::Url {
            matched_session_id: None,
            orca_session_id: None,
            conversation_url,
            chat_id,
        };
    }

    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        // 2a. Prefer orca_session_id match (highest updated_at, preferring records with URL)
        let by_orca = sessions
            .iter()
            .filter(|r| r.orca_session_id.as_deref().map(str::trim) == Some(sid))
            .max_by(|a, b| {
                (has_non_empty_url(a), a.updated_at_secs, a.created_at_secs, &a.session_id).cmp(&(
                    has_non_empty_url(b),
                    b.updated_at_secs,
                    b.created_at_secs,
                    &b.session_id,
                ))
            });

        // 2b. Fallback to internal session_id match
        let matched = by_orca.or_else(|| sessions.iter().find(|r| r.session_id == sid));

        if let Some(rec) = matched {
            if let Some(url) = rec
                .conversation_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return ResolvedShowTarget::Url {
                    matched_session_id: Some(rec.session_id.clone()),
                    orca_session_id: rec.orca_session_id.clone(),
                    conversation_url: url.to_string(),
                    chat_id: extract_gemini_chat_id(url),
                };
            }
            return ResolvedShowTarget::NoConversationUrl {
                matched_session_id: Some(rec.session_id.clone()),
                orca_session_id: rec.orca_session_id.clone(),
            };
        }

        // If --session was not found and no --cwd fallback was provided, report NotFound
        if cwd.map(str::trim).filter(|s| !s.is_empty()).is_none() {
            return ResolvedShowTarget::NotFound {
                query: format!("session '{}'", sid),
            };
        }
    }

    if let Some(raw_cwd) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        let norm_target = normalize_cwd_for_match(raw_cwd);
        let matching: Vec<&SessionRecord> = sessions
            .iter()
            .filter(|r| normalize_cwd_for_match(&r.cwd) == norm_target)
            .collect();

        if let Some(best_with_url) = matching
            .iter()
            .copied()
            .filter(|r| has_non_empty_url(r))
            .max_by(|a, b| {
                (a.updated_at_secs, a.created_at_secs, &a.session_id).cmp(&(
                    b.updated_at_secs,
                    b.created_at_secs,
                    &b.session_id,
                ))
            })
        {
            let url = best_with_url
                .conversation_url
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_string();
            return ResolvedShowTarget::Url {
                matched_session_id: Some(best_with_url.session_id.clone()),
                orca_session_id: best_with_url.orca_session_id.clone(),
                chat_id: extract_gemini_chat_id(&url),
                conversation_url: url,
            };
        }

        if let Some(best_no_url) = matching.iter().copied().max_by(|a, b| {
            (a.updated_at_secs, a.created_at_secs, &a.session_id).cmp(&(
                b.updated_at_secs,
                b.created_at_secs,
                &b.session_id,
            ))
        }) {
            return ResolvedShowTarget::NoConversationUrl {
                matched_session_id: Some(best_no_url.session_id.clone()),
                orca_session_id: best_no_url.orca_session_id.clone(),
            };
        }

        return ResolvedShowTarget::NotFound {
            query: format!("cwd '{}'", raw_cwd),
        };
    }

    ResolvedShowTarget::NoTarget
}

fn canonicalize_url_for_exact_match(url: &str) -> &str {
    url.trim()
        .split('#')
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
}

/// Find an open `type == "page"` CDP target matching `chat_id` or `conversation_url`.
pub fn find_matching_cdp_target<'a>(
    targets: &'a [CdpTarget],
    conversation_url: &str,
    chat_id: Option<&str>,
) -> Option<&'a CdpTarget> {
    let page_targets: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .collect();

    if let Some(cid) = chat_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = page_targets
            .iter()
            .copied()
            .find(|t| extract_gemini_chat_id(&t.url).as_deref() == Some(cid))
        {
            return Some(found);
        }
        if let Some(found) = page_targets
            .iter()
            .copied()
            .find(|t| t.url.contains("gemini.google.com") && t.url.contains(cid))
        {
            return Some(found);
        }
    }

    let wanted = canonicalize_url_for_exact_match(conversation_url);
    if !wanted.is_empty() {
        if let Some(found) = page_targets
            .iter()
            .copied()
            .find(|t| canonicalize_url_for_exact_match(&t.url) == wanted)
        {
            return Some(found);
        }
    }

    None
}

/// Activate an existing matching Gemini Web tab via CDP (proxy-bypass), or open a new tab if absent.
pub async fn activate_or_open_cdp_tab(
    cdp: &CdpClient,
    conversation_url: &str,
    chat_id: Option<&str>,
) -> Result<(ShowChromeTabAction, String), String> {
    let targets = cdp.list_targets().await?;
    if let Some(target) = find_matching_cdp_target(&targets, conversation_url, chat_id) {
        cdp.focus_tab(&target.id, target.web_socket_debugger_url.as_deref())
            .await?;
        return Ok((ShowChromeTabAction::Activated, target.id.clone()));
    }

    let new_target_id = cdp.open_and_activate_tab(conversation_url).await?;
    Ok((ShowChromeTabAction::Opened, new_target_id))
}

/// Pick the best session among multiple candidate IDs (e.g. multiple `done` Gemini chats in a
/// multi-chat workspace/Bot folder) by cross-checking `sessions.json` (`conversation_url` +
/// `updated_at_secs`) against Orca's read-only `agent-session-domain.db` activity timestamps (ms).
pub fn resolve_show_target_from_candidates(
    sessions: &[SessionRecord],
    explicit_url: Option<&str>,
    candidate_sessions: &[String],
    cwd: Option<&str>,
    orca_activity_ms: &HashMap<String, u64>,
) -> ResolvedShowTarget {
    if explicit_url.map(str::trim).filter(|s| !s.is_empty()).is_some()
        || candidate_sessions.len() <= 1
    {
        return resolve_show_target(
            sessions,
            explicit_url,
            candidate_sessions.first().map(String::as_str),
            cwd,
        );
    }

    // Score each candidate session that exists in sessions.json
    let mut best_rec: Option<(&SessionRecord, (u8, u64, usize))> = None;
    for (idx, raw_sid) in candidate_sessions.iter().enumerate() {
        let sid = raw_sid.trim();
        if sid.is_empty() {
            continue;
        }
        let matched = sessions
            .iter()
            .filter(|r| r.orca_session_id.as_deref().map(str::trim) == Some(sid))
            .max_by(|a, b| {
                (has_non_empty_url(a), a.updated_at_secs, a.created_at_secs, &a.session_id).cmp(&(
                    has_non_empty_url(b),
                    b.updated_at_secs,
                    b.created_at_secs,
                    &b.session_id,
                ))
            })
            .or_else(|| sessions.iter().find(|r| r.session_id == sid));

        if let Some(rec) = matched {
            let has_url_tier = if has_non_empty_url(rec) { 1u8 } else { 0u8 };
            let orca_ts = rec
                .orca_session_id
                .as_deref()
                .and_then(|oid| orca_activity_ms.get(oid).copied())
                .or_else(|| orca_activity_ms.get(sid).copied())
                .unwrap_or(0);
            let local_ts = rec.updated_at_secs.saturating_mul(1000);
            let activity = orca_ts.max(local_ts);
            // Reverse idx so earlier candidate wins exact tie
            let key = (has_url_tier, activity, usize::MAX - idx);
            if best_rec.as_ref().map(|(_, k)| key > *k).unwrap_or(true) {
                best_rec = Some((rec, key));
            }
        }
    }

    if let Some((rec, _)) = best_rec {
        if let Some(url) = rec
            .conversation_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return ResolvedShowTarget::Url {
                matched_session_id: Some(rec.session_id.clone()),
                orca_session_id: rec.orca_session_id.clone(),
                conversation_url: url.to_string(),
                chat_id: extract_gemini_chat_id(url),
            };
        }
        return ResolvedShowTarget::NoConversationUrl {
            matched_session_id: Some(rec.session_id.clone()),
            orca_session_id: rec.orca_session_id.clone(),
        };
    }

    if cwd.map(str::trim).filter(|s| !s.is_empty()).is_some() {
        return resolve_show_target(sessions, None, None, cwd);
    }

    ResolvedShowTarget::NotFound {
        query: format!("{} candidate session(s)", candidate_sessions.len()),
    }
}

/// Execute `gemini-web-acp show-chrome`:
/// 1. Read-only lookup of target URL (from `--url` / `--session` / `--cwd`) without mutating
///    `config.json` or `sessions.json`.
/// 2. If a target URL was resolved, activate its existing CDP tab or open it in a new tab.
/// 3. Restore and foreground the dedicated Chrome window.
pub async fn run_show_chrome(args: &ShowChromeArgs) -> ShowChromeResult {
    let sessions = match load_sessions_readonly(&args.data_dir) {
        Ok(list) => list,
        Err(e) => {
            eprintln!(
                "[gemini-web-acp] warning: failed reading sessions.json during show-chrome: {}",
                e
            );
            Vec::new()
        }
    };

    let candidate_list: Vec<String> = if !args.candidate_sessions.is_empty() {
        args.candidate_sessions.clone()
    } else if let Some(ref s) = args.session {
        vec![s.clone()]
    } else {
        Vec::new()
    };

    let orca_activity_ms = if args.url.is_none() && candidate_list.len() > 1 {
        if let Some(db_path) = resolve_orca_db_path(None) {
            let ids_clone = candidate_list.clone();
            tokio::task::spawn_blocking(move || query_orca_session_activity_ms(&db_path, &ids_clone))
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default()
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    let resolved = resolve_show_target_from_candidates(
        &sessions,
        args.url.as_deref(),
        &candidate_list,
        args.cwd.as_deref(),
        &orca_activity_ms,
    );

    let (matched_session_id, orca_session_id, conversation_url, tab_action, mut tab_note) =
        match resolved {
            ResolvedShowTarget::Url {
                matched_session_id,
                orca_session_id,
                conversation_url,
                chat_id,
            } => {
                let cdp = CdpClient::new(args.cdp_url.clone());
                match activate_or_open_cdp_tab(&cdp, &conversation_url, chat_id.as_deref()).await {
                    Ok((action, _target_id)) => {
                        let note = match action {
                            ShowChromeTabAction::Activated => {
                                format!("Activated existing tab for {}", conversation_url)
                            }
                            ShowChromeTabAction::Opened => {
                                format!("Opened new tab for {}", conversation_url)
                            }
                            _ => String::new(),
                        };
                        (
                            matched_session_id,
                            orca_session_id,
                            Some(conversation_url),
                            action,
                            note,
                        )
                    }
                    Err(e) => (
                        matched_session_id,
                        orca_session_id,
                        Some(conversation_url),
                        ShowChromeTabAction::None,
                        format!("Tab switch skipped (CDP error: {})", e),
                    ),
                }
            }
            ResolvedShowTarget::NoConversationUrl {
                matched_session_id,
                orca_session_id,
            } => (
                matched_session_id,
                orca_session_id,
                None,
                ShowChromeTabAction::NoConversationUrl,
                "Matched session has no Gemini conversation URL yet".to_string(),
            ),
            ResolvedShowTarget::NotFound { query } => (
                None,
                None,
                None,
                ShowChromeTabAction::NotFound,
                format!("No matching Gemini session found for {}", query),
            ),
            ResolvedShowTarget::NoTarget => (
                None,
                None,
                None,
                ShowChromeTabAction::None,
                String::new(),
            ),
        };

    match show_chrome_windows(&args.cdp_url, &args.data_dir) {
        Ok(summary) => {
            let win_msg = format!(
                "Restored {} dedicated Chrome window(s) (PID {:?}) on-screen at ({}, {}, {}x{}).",
                summary.affected_windows,
                summary.matched_pids,
                summary.target_rect.x,
                summary.target_rect.y,
                summary.target_rect.width,
                summary.target_rect.height
            );
            let message = if tab_note.is_empty() {
                win_msg
            } else {
                format!("{} {}", win_msg, tab_note)
            };
            ShowChromeResult {
                ok: true,
                window_shown: true,
                matched_session_id,
                orca_session_id,
                conversation_url,
                tab_action,
                message,
            }
        }
        Err(err) => {
            if tab_note.is_empty() {
                tab_note = err;
            } else {
                tab_note = format!("{} ({})", err, tab_note);
            }
            ShowChromeResult {
                ok: false,
                window_shown: false,
                matched_session_id,
                orca_session_id,
                conversation_url,
                tab_action,
                message: tab_note,
            }
        }
    }
}
