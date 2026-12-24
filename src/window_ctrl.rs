use crate::cdp::parse_http_host_port;
use serde::{Deserialize, Serialize};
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
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut WinRect,
            f_win_ini: u32,
        ) -> i32;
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
        let saved_rect = load_window_state(data_dir)
            .map(|s| s.rect)
            .unwrap_or_default();
        let restored = clamp_rect_to_work_area(saved_rect, work_area);

        for &hwnd in &hwnds {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let new_ex = (ex & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
                SetWindowPos(
                    hwnd,
                    0,
                    restored.x,
                    restored.y,
                    restored.width,
                    restored.height,
                    SWP_NOZORDER | SWP_FRAMECHANGED,
                );
                ShowWindow(hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(hwnd);
            }
        }

        let _ = save_window_state(
            data_dir,
            &WindowState {
                rect: restored,
                hidden: false,
            },
        );

        Ok(WindowActionSummary {
            matched_pids: pids,
            affected_windows: hwnds.len(),
            target_rect: restored,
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
