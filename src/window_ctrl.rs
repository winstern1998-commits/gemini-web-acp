use crate::cdp::{CdpClient, CdpTarget};
use crate::cli::ShowChromeArgs;
use crate::config::resolve_max_open_tabs;
use crate::gemini_web::{extract_gemini_chat_id, is_valid_gemini_chat_id};
use crate::session::{load_sessions_readonly, SessionRecord};
use crate::sync_deletes::{
    query_orca_active_tab, query_orca_session_activity_ms, query_orca_session_record,
    resolve_orca_db_path, resolve_orca_profile_db_path, OrcaActiveTab,
};
use crate::tab_pool::{
    find_idle_bare_app_tab, plan_extra_bare_app_tabs_to_close, ManagedTabStore,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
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

/// Pure helper evaluating whether a top-level dedicated Chrome Win32 window is currently
/// visible on-screen to the user (i.e. visible, not minimized, without `WS_EX_TOOLWINDOW`,
/// and intersecting the virtual desktop).
pub fn is_win32_window_considered_visible(
    is_visible: bool,
    ex_style: isize,
    is_iconic: bool,
    rect: SavedWindowRect,
    virtual_screen: WorkArea,
) -> bool {
    const WS_EX_TOOLWINDOW_FLAG: isize = 0x0000_0080;
    is_visible
        && (ex_style & WS_EX_TOOLWINDOW_FLAG) == 0
        && !is_iconic
        && is_rect_on_screen(rect, virtual_screen)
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
    pub foreground_verified: bool,
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use crate::cdp::parse_http_host_port;
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::os::raw::c_char;
    use std::os::windows::process::CommandExt;
    use std::process::Command as StdCommand;
    use std::time::Duration;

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
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_NOSENDCHANGING: u32 = 0x0400;
    const GW_OWNER: u32 = 4;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const SPI_GETWORKAREA: u32 = 0x0030;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;
    const INPUT_KEYBOARD: u32 = 1;
    const VK_MENU: u16 = 0x12;
    const MAPVK_VK_TO_VSC: u32 = 0;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union InputUnion {
        mi: MouseInput,
        ki: KeybdInput,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        input_type: u32,
        u: InputUnion,
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    type NtQueryInformationProcessFn = unsafe extern "system" fn(
        *mut c_void,
        u32,
        *mut u8,
        u32,
        *mut u32,
    ) -> i32;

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
        fn IsWindowVisible(hwnd: isize) -> i32;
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
        fn SetActiveWindow(hwnd: isize) -> isize;
        fn GetForegroundWindow() -> isize;
        fn BringWindowToTop(hwnd: isize) -> i32;
        fn AllowSetForegroundWindow(dw_process_id: u32) -> i32;
        fn SwitchToThisWindow(hwnd: isize, f_alt_tab: i32);
        fn MapVirtualKeyW(u_code: u32, u_map_type: u32) -> u32;
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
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
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetModuleHandleA(lp_module_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
    }

    unsafe fn send_plain_alt_key_event(scan: u16, key_up: bool) {
        let flags = if key_up { KEYEVENTF_KEYUP } else { 0 };
        let input = Input {
            input_type: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    w_vk: VK_MENU,
                    w_scan: scan,
                    dw_flags: flags,
                    time: 0,
                    dw_extra_info: 0,
                },
            },
        };
        SendInput(1, &input as *const Input, std::mem::size_of::<Input>() as i32);
    }

    struct AltKeyGuard {
        pressed: bool,
        scan: u16,
    }

    impl AltKeyGuard {
        unsafe fn press() -> Self {
            let scan = MapVirtualKeyW(VK_MENU as u32, MAPVK_VK_TO_VSC) as u16;
            send_plain_alt_key_event(scan, false);
            Self {
                pressed: true,
                scan,
            }
        }

        unsafe fn release(&mut self) {
            if self.pressed {
                send_plain_alt_key_event(self.scan, true);
                self.pressed = false;
            }
        }
    }

    impl Drop for AltKeyGuard {
        fn drop(&mut self) {
            unsafe {
                self.release();
            }
        }
    }

    struct ThreadAttachGuard {
        pairs: Vec<(u32, u32)>,
    }

    impl ThreadAttachGuard {
        fn new() -> Self {
            Self { pairs: Vec::new() }
        }

        unsafe fn attach(&mut self, from_tid: u32, to_tid: u32) {
            if from_tid == 0 || to_tid == 0 || from_tid == to_tid {
                return;
            }
            if self.pairs.contains(&(from_tid, to_tid)) {
                return;
            }
            if AttachThreadInput(from_tid, to_tid, 1) != 0 {
                self.pairs.push((from_tid, to_tid));
            }
        }
    }

    impl Drop for ThreadAttachGuard {
        fn drop(&mut self) {
            unsafe {
                for &(from_tid, to_tid) in self.pairs.iter().rev() {
                    AttachThreadInput(from_tid, to_tid, 0);
                }
            }
        }
    }

    unsafe fn force_foreground_window(hwnd: isize) -> bool {
        if GetForegroundWindow() == hwnd {
            return true;
        }

        let mut target_pid: u32 = 0;
        let target_tid = GetWindowThreadProcessId(hwnd, &mut target_pid as *mut u32);
        if target_pid != 0 {
            AllowSetForegroundWindow(target_pid);
        }
        AllowSetForegroundWindow(ASFW_ANY);

        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }

        let mut promoted_topmost = false;

        for attempt in 0..3 {
            let fg = GetForegroundWindow();
            if fg == hwnd {
                break;
            }

            let cur_tid = GetCurrentThreadId();
            let fg_tid = if fg != 0 {
                GetWindowThreadProcessId(fg, std::ptr::null_mut())
            } else {
                0
            };

            let mut attach = ThreadAttachGuard::new();
            attach.attach(cur_tid, fg_tid);
            attach.attach(fg_tid, target_tid);
            attach.attach(cur_tid, target_tid);

            BringWindowToTop(hwnd);
            SetActiveWindow(hwnd);
            SetForegroundWindow(hwnd);

            if GetForegroundWindow() != hwnd {
                // Bypass Windows foreground-lock timeout (e.g. SPI_GETFOREGROUNDLOCKTIMEOUT=2147483647)
                // when spawned from a hidden background worker: pulse plain VK_MENU (no EXTENDEDKEY,
                // real hardware scan code, RAII-guaranteed KEYEVENTF_KEYUP), allow brief settle,
                // raise to HWND_TOPMOST and activate BEFORE demoting HWND_NOTOPMOST.
                let mut alt = AltKeyGuard::press();
                std::thread::sleep(Duration::from_millis(20));

                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                promoted_topmost = true;
                BringWindowToTop(hwnd);
                SetActiveWindow(hwnd);
                SetForegroundWindow(hwnd);
                if GetForegroundWindow() != hwnd {
                    SwitchToThisWindow(hwnd, 1);
                    SetForegroundWindow(hwnd);
                }
                alt.release();

                // Give Windows a short settle window to complete foreground handoff while still TOPMOST
                for _ in 0..4 {
                    if GetForegroundWindow() == hwnd {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                    BringWindowToTop(hwnd);
                    SetForegroundWindow(hwnd);
                }
            }

            drop(attach);

            if GetForegroundWindow() == hwnd {
                break;
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(35));
            }
        }

        if promoted_topmost {
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            if GetForegroundWindow() != hwnd {
                BringWindowToTop(hwnd);
                SetForegroundWindow(hwnd);
            }
        }

        GetForegroundWindow() == hwnd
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

    fn read_process_cmdline_native(pid: u32) -> Option<String> {
        unsafe {
            let ntdll = GetModuleHandleA(b"ntdll.dll\0".as_ptr() as *const c_char);
            if ntdll.is_null() {
                return None;
            }
            let sym = GetProcAddress(
                ntdll,
                b"NtQueryInformationProcess\0".as_ptr() as *const c_char,
            );
            if sym.is_null() {
                return None;
            }
            let nt_query: NtQueryInformationProcessFn = std::mem::transmute(sym);

            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }

            let word_size = std::mem::size_of::<usize>();
            let mut buf: Vec<usize> = vec![0usize; 4096 / word_size];
            let mut buf_bytes = buf.len() * word_size;
            let mut ret_len: u32 = 0;
            let mut status = nt_query(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr() as *mut u8,
                buf_bytes as u32,
                &mut ret_len as *mut u32,
            );
            if status < 0 && ret_len > buf_bytes as u32 && ret_len <= 1_048_576 {
                let needed_bytes = ret_len as usize + 64;
                let needed_words = needed_bytes.div_ceil(word_size);
                buf.resize(needed_words, 0usize);
                buf_bytes = buf.len() * word_size;
                status = nt_query(
                    handle,
                    PROCESS_COMMAND_LINE_INFORMATION,
                    buf.as_mut_ptr() as *mut u8,
                    buf_bytes as u32,
                    &mut ret_len as *mut u32,
                );
            }
            CloseHandle(handle);

            if status < 0 || buf_bytes < std::mem::size_of::<UnicodeString>() {
                return None;
            }

            let us = std::ptr::read_unaligned(buf.as_ptr() as *const UnicodeString);
            if us.buffer.is_null() || us.length == 0 || (us.length as usize) % 2 != 0 {
                return None;
            }

            let base_addr = buf.as_ptr() as usize;
            let end_addr = base_addr + buf_bytes;
            let str_start = us.buffer as usize;
            let str_bytes = us.length as usize;
            if str_start < base_addr || str_start.saturating_add(str_bytes) > end_addr {
                return None;
            }

            let offset = str_start - base_addr;
            let raw_bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf_bytes);
            let utf16_units: Vec<u16> = raw_bytes[offset..offset + str_bytes]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            Some(String::from_utf16_lossy(&utf16_units))
        }
    }

    unsafe extern "system" fn collect_chrome_window_pids_cb(hwnd: isize, l_param: isize) -> i32 {
        let pids = &mut *(l_param as *mut HashSet<u32>);
        if GetWindow(hwnd, GW_OWNER) != 0 {
            return 1;
        }
        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if len <= 0 {
            return 1;
        }
        if String::from_utf16_lossy(&class_buf[..len as usize]) != "Chrome_WidgetWin_1" {
            return 1;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid as *mut u32);
        if pid > 0 {
            pids.insert(pid);
        }
        1
    }

    fn find_dedicated_browser_pids_native(port: u16, profile_dir: &Path) -> Vec<u32> {
        let mut candidate_pids: HashSet<u32> = HashSet::new();
        unsafe {
            EnumWindows(
                collect_chrome_window_pids_cb,
                &mut candidate_pids as *mut HashSet<u32> as isize,
            );
        }
        let mut matched: Vec<u32> = candidate_pids
            .into_iter()
            .filter(|&pid| {
                read_process_cmdline_native(pid)
                    .map(|cmd| matches_dedicated_browser_cmdline(&cmd, port, profile_dir))
                    .unwrap_or(false)
            })
            .collect();
        matched.sort_unstable();
        matched
    }

    fn find_dedicated_browser_pids(port: u16, profile_dir: &Path) -> Result<Vec<u32>, String> {
        // Fast, zero-subprocess Win32 path (~1ms, no console flash or PowerShell startup overhead)
        let native_pids = find_dedicated_browser_pids_native(port, profile_dir);
        if !native_pids.is_empty() {
            return Ok(native_pids);
        }

        // Fallback to hidden PowerShell CIM query (with CREATE_NO_WINDOW so no console ever flashes)
        let output = StdCommand::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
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

    pub fn raise_chrome_windows_foreground(pids: &[u32]) -> bool {
        if pids.is_empty() {
            return false;
        }
        let hwnds = find_target_hwnds(pids);
        let mut verified = false;
        for &hwnd in &hwnds {
            unsafe {
                if force_foreground_window(hwnd) {
                    verified = true;
                }
            }
        }
        verified
    }

    /// Lightweight, zero-subprocess Win32 check: returns true if any top-level window of the
    /// dedicated Chrome process (matching `cdp_url` port or `<data_dir>/chrome-profile`) is
    /// currently visible on-screen without `WS_EX_TOOLWINDOW`.
    pub fn is_dedicated_chrome_window_visible_live(cdp_url: &str, data_dir: &Path) -> bool {
        let Ok((_, port)) = parse_http_host_port(cdp_url) else {
            return false;
        };
        let profile_dir = data_dir.join("chrome-profile");
        let pids = find_dedicated_browser_pids_native(port, &profile_dir);
        if pids.is_empty() {
            return false;
        }
        let hwnds = find_target_hwnds(&pids);
        if hwnds.is_empty() {
            return false;
        }
        let virtual_screen = get_virtual_screen();
        hwnds.into_iter().any(|hwnd| unsafe {
            let visible = IsWindowVisible(hwnd) != 0;
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let iconic = IsIconic(hwnd) != 0;
            let rect = read_window_rect(hwnd);
            is_win32_window_considered_visible(visible, ex, iconic, rect, virtual_screen)
        })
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
            foreground_verified: false,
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
        let mut foreground_verified = false;

        for (idx, &hwnd) in hwnds.iter().enumerate() {
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let is_hidden_style = (ex & WS_EX_TOOLWINDOW) != 0;
                // Check IsIconic BEFORE any ShowWindow call so minimized windows are restored cleanly
                let iconic = IsIconic(hwnd) != 0;
                let cur_rect = read_window_rect(hwnd);
                let on_screen = is_rect_on_screen(cur_rect, virtual_screen);

                if is_hidden_style {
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
                        SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                    ShowWindow(hwnd, if iconic { SW_RESTORE } else { SW_SHOWNORMAL });
                    // Re-apply SetWindowPos AFTER ShowWindow so Chromium cannot snap back to
                    // off-screen placement (e.g. (2120, 0))
                    SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        restored.x,
                        restored.y,
                        restored.width,
                        restored.height,
                        SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                } else if iconic {
                    ShowWindow(hwnd, SW_RESTORE);
                    let after_rect = read_window_rect(hwnd);
                    if !is_rect_on_screen(after_rect, virtual_screen) {
                        SetWindowPos(
                            hwnd,
                            HWND_TOP,
                            restored.x,
                            restored.y,
                            restored.width,
                            restored.height,
                            SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                        );
                    } else if idx == 0 {
                        final_rect = after_rect;
                    }
                } else if !on_screen {
                    ShowWindow(hwnd, SW_SHOWNORMAL);
                    SetWindowPos(
                        hwnd,
                        HWND_TOP,
                        restored.x,
                        restored.y,
                        restored.width,
                        restored.height,
                        SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                } else {
                    ShowWindow(hwnd, SW_SHOW);
                    if idx == 0 {
                        final_rect = cur_rect;
                    }
                }
                if force_foreground_window(hwnd) {
                    foreground_verified = true;
                }
            }
        }

        let _ = save_window_state(
            data_dir,
            &WindowState {
                rect: final_rect,
                hidden: false,
            },
        );

        Ok(WindowActionSummary {
            matched_pids: pids,
            affected_windows: hwnds.len(),
            target_rect: final_rect,
            foreground_verified,
        })
    }

    #[cfg(test)]
    pub(super) fn win32_input_struct_size() -> usize {
        std::mem::size_of::<Input>()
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

#[cfg(windows)]
fn raise_chrome_windows_foreground(pids: &[u32]) -> bool {
    win32::raise_chrome_windows_foreground(pids)
}

#[cfg(not(windows))]
pub fn hide_chrome_windows(_cdp_url: &str, _data_dir: &Path) -> Result<WindowActionSummary, String> {
    Err("hide-chrome is only supported on Windows".to_string())
}

#[cfg(not(windows))]
pub fn show_chrome_windows(_cdp_url: &str, _data_dir: &Path) -> Result<WindowActionSummary, String> {
    Err("show-chrome is only supported on Windows".to_string())
}

#[cfg(not(windows))]
fn raise_chrome_windows_foreground(_pids: &[u32]) -> bool {
    false
}

/// Returns `true` if the dedicated Chrome instance appears visible to the user, meaning
/// background idle tab cleanup should pause for this sweep:
/// 1. `<data_dir>/window-state.json` exists with `hidden == false`.
/// 2. On Windows, any live top-level `Chrome_WidgetWin_1` window belonging to this dedicated
///    Chrome process (matching `cdp_url` port / `<data_dir>/chrome-profile`) is visible on-screen
///    without `WS_EX_TOOLWINDOW`.
pub fn is_dedicated_chrome_visible(cdp_url: &str, data_dir: &Path) -> bool {
    if let Some(state) = load_window_state(data_dir) {
        if !state.hidden {
            return true;
        }
    }
    #[cfg(windows)]
    {
        if win32::is_dedicated_chrome_window_visible_live(cdp_url, data_dir) {
            return true;
        }
    }
    #[cfg(not(windows))]
    let _ = cdp_url;
    false
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShowChromeTabAction {
    Activated,
    Opened,
    ActivatedLiveTurn,
    None,
    NotFound,
    NoConversationUrl,
    NotAgentTab,
    NonGeminiSession,
    NotStarted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShowChromeResult {
    pub ok: bool,
    pub window_shown: bool,
    pub foreground_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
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
    LiveTab {
        matched_session_id: Option<String>,
        orca_session_id: Option<String>,
        target_id: String,
        url: String,
        ws_url: Option<String>,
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

/// Activate an existing matching Gemini Web tab via CDP, or reuse an idle bare `/app` tab /
/// open a new tab while registering it in [`ManagedTabStore`] and enforcing LRU eviction +
/// bare `/app` hygiene (never closing busy tabs or the last remaining page tab in Chrome).
pub async fn activate_or_open_cdp_tab_managed(
    cdp: &CdpClient,
    conversation_url: &str,
    chat_id: Option<&str>,
    session_key: &str,
    tab_store: &ManagedTabStore,
    max_open_tabs: usize,
) -> Result<(ShowChromeTabAction, String), String> {
    let targets = cdp.list_targets().await?;
    let mut live_page_ids: HashSet<String> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .map(|t| t.id.clone())
        .collect();
    let managed = tab_store.list();

    // 1. Existing matching tab -> focus it and touch in ManagedTabStore (preserving busy=true!)
    if let Some(target) = find_matching_cdp_target(&targets, conversation_url, chat_id) {
        cdp.focus_tab(&target.id, target.web_socket_debugger_url.as_deref())
            .await?;
        let _ = tab_store.touch_or_register_idle(
            &target.id,
            session_key,
            &target.url,
            Some(&live_page_ids),
        );
        let mut protected = HashSet::new();
        protected.insert(target.id.clone());
        let extra_bare =
            plan_extra_bare_app_tabs_to_close(&targets, &managed, &protected, 0, 1);
        let mut closed = Vec::new();
        for tid in &extra_bare {
            if live_page_ids.len() <= 1 {
                break;
            }
            if cdp.close_tab(tid).await.is_ok() {
                live_page_ids.remove(tid);
                closed.push(tid.clone());
            }
        }
        if !closed.is_empty() {
            let _ = tab_store.remove_targets(&closed);
        }
        return Ok((ShowChromeTabAction::Activated, target.id.clone()));
    }

    // 2. Missing tab -> prefer reusing an idle bare https://gemini.google.com/app tab by navigating it
    if let Some(idle_bare) = find_idle_bare_app_tab(&targets, &managed) {
        if let Ok(mut conn) = cdp.connect_to_target(&idle_bare.id).await {
            if conn.navigate(conversation_url).await.is_ok() {
                let _ = cdp
                    .focus_tab(&idle_bare.id, idle_bare.web_socket_debugger_url.as_deref())
                    .await;
                let _ = tab_store.touch_or_register_idle(
                    &idle_bare.id,
                    session_key,
                    conversation_url,
                    Some(&live_page_ids),
                );
                let mut protected = HashSet::new();
                protected.insert(idle_bare.id.clone());
                if let Ok(to_evict) = tab_store.plan_evictions_excluding(
                    &live_page_ids,
                    max_open_tabs,
                    &protected,
                    false,
                ) {
                    let mut closed = Vec::new();
                    for old_tid in &to_evict {
                        if live_page_ids.len() <= 1 {
                            break;
                        }
                        if cdp.close_tab(old_tid).await.is_ok() {
                            live_page_ids.remove(old_tid);
                            closed.push(old_tid.clone());
                        }
                    }
                    if !closed.is_empty() {
                        let _ = tab_store.remove_targets(&closed);
                    }
                }
                let extra_bare = plan_extra_bare_app_tabs_to_close(
                    &targets,
                    &tab_store.list(),
                    &protected,
                    0,
                    1,
                );
                let mut closed_bare = Vec::new();
                for tid in &extra_bare {
                    if !live_page_ids.contains(tid) || live_page_ids.len() <= 1 {
                        continue;
                    }
                    if cdp.close_tab(tid).await.is_ok() {
                        live_page_ids.remove(tid);
                        closed_bare.push(tid.clone());
                    }
                }
                if !closed_bare.is_empty() {
                    let _ = tab_store.remove_targets(&closed_bare);
                }
                return Ok((ShowChromeTabAction::Opened, idle_bare.id.clone()));
            }
        }
    }

    // 3. No reusable bare /app tab -> run LRU eviction before opening a new tab
    if let Ok(to_evict) = tab_store.plan_evictions(&live_page_ids, max_open_tabs) {
        let mut closed = Vec::new();
        for old_tid in &to_evict {
            if live_page_ids.len() <= 1 {
                break;
            }
            if cdp.close_tab(old_tid).await.is_ok() {
                live_page_ids.remove(old_tid);
                closed.push(old_tid.clone());
            }
        }
        if !closed.is_empty() {
            let _ = tab_store.remove_targets(&closed);
        }
    }

    let new_target_id = cdp.open_and_activate_tab(conversation_url).await?;
    live_page_ids.insert(new_target_id.clone());
    let _ = tab_store.touch_or_register_idle(
        &new_target_id,
        session_key,
        conversation_url,
        Some(&live_page_ids),
    );

    let mut protected = HashSet::new();
    protected.insert(new_target_id.clone());
    let extra_bare = plan_extra_bare_app_tabs_to_close(
        &targets,
        &tab_store.list(),
        &protected,
        0,
        1,
    );
    let mut closed_bare = Vec::new();
    for tid in &extra_bare {
        if !live_page_ids.contains(tid) || live_page_ids.len() <= 1 {
            continue;
        }
        if cdp.close_tab(tid).await.is_ok() {
            live_page_ids.remove(tid);
            closed_bare.push(tid.clone());
        }
    }
    if !closed_bare.is_empty() {
        let _ = tab_store.remove_targets(&closed_bare);
    }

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

// Assumption: ORCA-A03 (see docs/ORCA_ASSUMPTIONS.md)
/// Match a `sessions.json` record for an authoritative Orca active tab:
/// 1. Match `session_id == adopted_native_id` FIRST (handles legacy sessions where
///    `orca_session_id` is `null` AND cleanly disambiguates duplicate `orca_session_id` rows).
/// 2. Fallback to `orca_session_id == orca_session_id` (preferring records with a URL, then newest).
pub fn match_session_for_orca_active_tab<'a>(
    sessions: &'a [SessionRecord],
    orca_session_id: &str,
    adopted_native_id: Option<&str>,
) -> Option<&'a SessionRecord> {
    if let Some(native_id) = adopted_native_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(by_native) = sessions.iter().find(|r| r.session_id == native_id) {
            return Some(by_native);
        }
    }

    let trimmed_orca = orca_session_id.trim();
    if trimmed_orca.is_empty() {
        return None;
    }

    sessions
        .iter()
        .filter(|r| r.orca_session_id.as_deref().map(str::trim) == Some(trimmed_orca))
        .max_by(|a, b| {
            (has_non_empty_url(a), a.updated_at_secs, a.created_at_secs, &a.session_id).cmp(&(
                has_non_empty_url(b),
                b.updated_at_secs,
                b.created_at_secs,
                &b.session_id,
            ))
        })
}

/// Scenario H helper: inspect `managed-tabs.json` first (fast local read), and only if a managed
/// tab belongs to one of `session_ids`, verify it is still live in CDP `/json/list`
/// (preferring `busy == true`, then highest `last_used_ms`).
pub async fn find_live_managed_tab_for_sessions(
    data_dir: &Path,
    cdp_url: &str,
    session_ids: &[&str],
) -> Option<(String, String, Option<String>)> {
    let wanted: HashSet<&str> = session_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return None;
    }

    let tab_store = ManagedTabStore::new(data_dir);
    let mut matching_managed: Vec<_> = tab_store
        .list()
        .into_iter()
        .filter(|t| wanted.contains(t.session_id.as_str()))
        .collect();
    if matching_managed.is_empty() {
        return None;
    }
    matching_managed.sort_by_key(|t| std::cmp::Reverse((t.busy, t.last_used_ms)));

    let cdp = CdpClient::new(cdp_url.to_string());
    let targets = cdp.list_targets().await.ok()?;
    let page_by_id: HashMap<&str, &CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .map(|t| (t.id.as_str(), t))
        .collect();

    for m in matching_managed {
        if let Some(target) = page_by_id.get(m.target_id.as_str()) {
            return Some((
                target.id.clone(),
                target.url.clone(),
                target.web_socket_debugger_url.clone(),
            ));
        }
    }
    None
}

enum ActiveTabResolution {
    EarlyReturn(ShowChromeResult),
    Resolved {
        target: ResolvedShowTarget,
        active_provider: Option<String>,
    },
    Unavailable,
}

async fn try_resolve_via_orca_active_tab(
    args: &ShowChromeArgs,
    sessions: &[SessionRecord],
) -> ActiveTabResolution {
    let Some(profile_db_path) = resolve_orca_profile_db_path(args.orca_profile_db_path.as_deref())
    else {
        return ActiveTabResolution::Unavailable;
    };
    if !profile_db_path.is_file() {
        return ActiveTabResolution::Unavailable;
    }

    let worktree_override = args.worktree.clone();
    let profile_db_clone = profile_db_path.clone();
    let active_tab_res = tokio::task::spawn_blocking(move || {
        query_orca_active_tab(&profile_db_clone, worktree_override.as_deref())
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .flatten();

    let Some(active_tab) = active_tab_res else {
        return ActiveTabResolution::Unavailable;
    };

    match active_tab {
        OrcaActiveTab::NonAgentTab { .. } => ActiveTabResolution::EarlyReturn(ShowChromeResult {
            ok: true,
            window_shown: false,
            foreground_verified: false,
            resolved_from: Some("orca_active_tab".to_string()),
            active_provider: None,
            matched_session_id: None,
            orca_session_id: None,
            conversation_url: None,
            tab_action: ShowChromeTabAction::NotAgentTab,
            message: "当前标签页不是 AI 会话标签页（如需查看后台浏览器，请点「显示 Chrome」）"
                .to_string(),
        }),
        OrcaActiveTab::AgentSession {
            orca_session_id,
            agent_hint,
            ..
        } => {
            let Some(agent_db_path) = resolve_orca_db_path(args.orca_db_path.as_deref()) else {
                return ActiveTabResolution::Unavailable;
            };
            if !agent_db_path.is_file() {
                return ActiveTabResolution::Unavailable;
            }

            let oid_clone = orca_session_id.clone();
            let agent_db_clone = agent_db_path.clone();
            let rec_query = tokio::task::spawn_blocking(move || {
                query_orca_session_record(&agent_db_clone, &oid_clone)
            })
            .await
            .ok();

            let rec_info = match rec_query {
                Some(Ok(Some(info))) => info,
                Some(Ok(None)) => {
                    // Record not yet persisted in agent_session_records; honor non-gemini hint if present
                    if let Some(hint) = agent_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        if !hint.eq_ignore_ascii_case("gemini") {
                            return ActiveTabResolution::EarlyReturn(ShowChromeResult {
                                ok: true,
                                window_shown: false,
                                foreground_verified: false,
                                resolved_from: Some("orca_active_tab".to_string()),
                                active_provider: Some(hint.to_string()),
                                matched_session_id: None,
                                orca_session_id: Some(orca_session_id),
                                conversation_url: None,
                                tab_action: ShowChromeTabAction::NonGeminiSession,
                                message: format!(
                                    "当前标签页为 {} 会话，非 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）",
                                    hint
                                ),
                            });
                        }
                        return ActiveTabResolution::EarlyReturn(ShowChromeResult {
                            ok: true,
                            window_shown: false,
                            foreground_verified: false,
                            resolved_from: Some("orca_active_tab".to_string()),
                            active_provider: Some("gemini".to_string()),
                            matched_session_id: None,
                            orca_session_id: Some(orca_session_id),
                            conversation_url: None,
                            tab_action: ShowChromeTabAction::NotStarted,
                            message: "当前 Gemini 会话尚未开始对话（发一条消息后再试，或点「显示 Chrome」）".to_string(),
                        });
                    }
                    return ActiveTabResolution::Unavailable;
                }
                _ => return ActiveTabResolution::Unavailable,
            };

            let provider = rec_info
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| agent_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                .unwrap_or("unknown");

            if !provider.eq_ignore_ascii_case("gemini") {
                return ActiveTabResolution::EarlyReturn(ShowChromeResult {
                    ok: true,
                    window_shown: false,
                    foreground_verified: false,
                    resolved_from: Some("orca_active_tab".to_string()),
                    active_provider: Some(provider.to_string()),
                    matched_session_id: None,
                    orca_session_id: Some(orca_session_id),
                    conversation_url: None,
                    tab_action: ShowChromeTabAction::NonGeminiSession,
                    message: format!(
                        "当前标签页为 {} 会话，非 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）",
                        provider
                    ),
                });
            }

            let adopted_native_id = rec_info
                .adopted_native_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if adopted_native_id.is_none() {
                // Check if sessions.json somehow already has a URL mapped by orca_session_id
                if let Some(rec) =
                    match_session_for_orca_active_tab(sessions, &orca_session_id, None)
                {
                    if let Some(url) = rec
                        .conversation_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return ActiveTabResolution::Resolved {
                            target: ResolvedShowTarget::Url {
                                matched_session_id: Some(rec.session_id.clone()),
                                orca_session_id: Some(orca_session_id),
                                chat_id: extract_gemini_chat_id(url),
                                conversation_url: url.to_string(),
                            },
                            active_provider: Some("gemini".to_string()),
                        };
                    }
                }
                // Scenario H: brand-new Gemini chat before first message sent
                return ActiveTabResolution::EarlyReturn(ShowChromeResult {
                    ok: true,
                    window_shown: false,
                    foreground_verified: false,
                    resolved_from: Some("orca_active_tab".to_string()),
                    active_provider: Some("gemini".to_string()),
                    matched_session_id: None,
                    orca_session_id: Some(orca_session_id),
                    conversation_url: None,
                    tab_action: ShowChromeTabAction::NotStarted,
                    message: "当前 Gemini 会话尚未开始对话（发一条消息后再试，或点「显示 Chrome」）"
                        .to_string(),
                });
            }

            let native_id = adopted_native_id.unwrap();
            let matched =
                match_session_for_orca_active_tab(sessions, &orca_session_id, Some(native_id));

            if let Some(rec) = matched {
                if let Some(url) = rec
                    .conversation_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return ActiveTabResolution::Resolved {
                        target: ResolvedShowTarget::Url {
                            matched_session_id: Some(rec.session_id.clone()),
                            orca_session_id: Some(orca_session_id),
                            chat_id: extract_gemini_chat_id(url),
                            conversation_url: url.to_string(),
                        },
                        active_provider: Some("gemini".to_string()),
                    };
                }
            }

            // Scenario H (mid-first-turn): no conversation_url persisted yet; check managed-tabs.json + live CDP
            let mut lookup_ids = vec![native_id, orca_session_id.as_str()];
            if let Some(rec) = matched {
                lookup_ids.push(rec.session_id.as_str());
            }
            if let Some((target_id, url, ws_url)) =
                find_live_managed_tab_for_sessions(&args.data_dir, &args.cdp_url, &lookup_ids).await
            {
                return ActiveTabResolution::Resolved {
                    target: ResolvedShowTarget::LiveTab {
                        matched_session_id: Some(
                            matched
                                .map(|r| r.session_id.clone())
                                .unwrap_or_else(|| native_id.to_string()),
                        ),
                        orca_session_id: Some(orca_session_id),
                        target_id,
                        url,
                        ws_url,
                    },
                    active_provider: Some("gemini".to_string()),
                };
            }

            // Neither conversation_url nor live managed tab exists
            ActiveTabResolution::EarlyReturn(ShowChromeResult {
                ok: true,
                window_shown: false,
                foreground_verified: false,
                resolved_from: Some("orca_active_tab".to_string()),
                active_provider: Some("gemini".to_string()),
                matched_session_id: Some(
                    matched
                        .map(|r| r.session_id.clone())
                        .unwrap_or_else(|| native_id.to_string()),
                ),
                orca_session_id: Some(orca_session_id),
                conversation_url: None,
                tab_action: ShowChromeTabAction::NoConversationUrl,
                message: "当前会话尚未生成 Gemini 网页链接，未弹出 Chrome（发一条消息后再试，或点「显示 Chrome」）"
                    .to_string(),
            })
        }
    }
}

/// Execute `gemini-web-acp show-chrome`:
/// 1. Read-only lookup of target URL:
///    - Explicit `--url` takes top priority (`resolved_from: "explicit_arg"`).
///    - When `--worktree`, `--orca-profile-db` (or `GEMINI_WEB_ACP_ORCA_PROFILE_DB`), or bare
///      `--require-target` is used, consult Orca's `profile-state.db` + `agent-session-domain.db`
///      authoritatively (`resolved_from: "orca_active_tab"`).
///    - When `profile-state.db` is unavailable or not requested, fall back cleanly to `--session`
///      candidates / `--cwd` (`resolved_from: "agents_list_fallback"` or `"explicit_arg"`).
///    - When `--require-target` is set and no valid target resolves, return early
///      (`ok: true, window_shown: false, foreground_verified: false`) WITHOUT showing Chrome.
/// 2. Reveal and restore the dedicated Chrome window FIRST (on-screen with `WS_EX_APPWINDOW`).
/// 3. If a target URL or live turn tab resolved, activate/open it via CDP (`Page.bringToFront`).
/// 4. Perform a final verified foreground raise and propagate `foreground_verified: bool`.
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

    let has_env_profile_db = std::env::var("GEMINI_WEB_ACP_ORCA_PROFILE_DB")
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    let should_try_orca_active_tab = args.url.is_none()
        && (args.worktree.is_some()
            || args.orca_profile_db_path.is_some()
            || has_env_profile_db
            || (args.require_target && candidate_list.is_empty() && args.cwd.is_none()));

    let mut resolved_from: Option<String> = None;
    let mut active_provider: Option<String> = None;
    let mut resolved_opt: Option<ResolvedShowTarget> = None;

    if should_try_orca_active_tab {
        match try_resolve_via_orca_active_tab(args, &sessions).await {
            ActiveTabResolution::EarlyReturn(res) => return res,
            ActiveTabResolution::Resolved {
                target,
                active_provider: prov,
            } => {
                resolved_from = Some("orca_active_tab".to_string());
                active_provider = prov;
                resolved_opt = Some(target);
            }
            ActiveTabResolution::Unavailable => {}
        }
    }

    let mut resolved = if let Some(target) = resolved_opt {
        target
    } else {
        let orca_activity_ms = if args.url.is_none() && candidate_list.len() > 1 {
            if let Some(db_path) = resolve_orca_db_path(args.orca_db_path.as_deref()) {
                let ids_clone = candidate_list.clone();
                tokio::task::spawn_blocking(move || {
                    query_orca_session_activity_ms(&db_path, &ids_clone)
                })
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

        if args.url.is_some() {
            resolved_from = Some("explicit_arg".to_string());
        } else if should_try_orca_active_tab && (!candidate_list.is_empty() || args.cwd.is_some())
        {
            resolved_from = Some("agents_list_fallback".to_string());
        } else if !candidate_list.is_empty() || args.cwd.is_some() {
            resolved_from = Some(if candidate_list.len() > 1 {
                "agents_list_fallback".to_string()
            } else {
                "explicit_arg".to_string()
            });
        }

        resolve_show_target_from_candidates(
            &sessions,
            args.url.as_deref(),
            &candidate_list,
            args.cwd.as_deref(),
            &orca_activity_ms,
        )
    };

    // Scenario H fallback: if a matched session has no conversation_url yet, check managed-tabs.json + live CDP
    if let ResolvedShowTarget::NoConversationUrl {
        ref matched_session_id,
        ref orca_session_id,
    } = resolved
    {
        let mut lookup_ids: Vec<&str> = Vec::new();
        if let Some(ref s) = matched_session_id {
            lookup_ids.push(s.as_str());
        }
        if let Some(ref o) = orca_session_id {
            lookup_ids.push(o.as_str());
        }
        if let Some((target_id, url, ws_url)) =
            find_live_managed_tab_for_sessions(&args.data_dir, &args.cdp_url, &lookup_ids).await
        {
            resolved = ResolvedShowTarget::LiveTab {
                matched_session_id: matched_session_id.clone(),
                orca_session_id: orca_session_id.clone(),
                target_id,
                url,
                ws_url,
            };
        }
    }

    // 1. Honor --require-target: if no valid conversation URL or live tab resolved, do NOT pop Chrome.
    if args.require_target {
        match &resolved {
            ResolvedShowTarget::Url { .. } | ResolvedShowTarget::LiveTab { .. } => {}
            ResolvedShowTarget::NoConversationUrl {
                matched_session_id,
                orca_session_id,
            } => {
                return ShowChromeResult {
                    ok: true,
                    window_shown: false,
                    foreground_verified: false,
                    resolved_from,
                    active_provider,
                    matched_session_id: matched_session_id.clone(),
                    orca_session_id: orca_session_id.clone(),
                    conversation_url: None,
                    tab_action: ShowChromeTabAction::NoConversationUrl,
                    message: "Matched session has no Gemini conversation URL yet; Chrome window kept hidden (--require-target).".to_string(),
                };
            }
            ResolvedShowTarget::NotFound { query } => {
                return ShowChromeResult {
                    ok: true,
                    window_shown: false,
                    foreground_verified: false,
                    resolved_from,
                    active_provider,
                    matched_session_id: None,
                    orca_session_id: None,
                    conversation_url: None,
                    tab_action: ShowChromeTabAction::NotFound,
                    message: format!(
                        "No matching Gemini session found for {}; Chrome window kept hidden (--require-target).",
                        query
                    ),
                };
            }
            ResolvedShowTarget::NoTarget => {
                return ShowChromeResult {
                    ok: true,
                    window_shown: false,
                    foreground_verified: false,
                    resolved_from,
                    active_provider,
                    matched_session_id: None,
                    orca_session_id: None,
                    conversation_url: None,
                    tab_action: ShowChromeTabAction::NotFound,
                    message: "No target Gemini session or URL resolved; Chrome window kept hidden (--require-target).".to_string(),
                };
            }
        }
    }

    // 2. Reveal & restore dedicated Chrome window FIRST (on-screen with WS_EX_APPWINDOW)
    let summary = match show_chrome_windows(&args.cdp_url, &args.data_dir) {
        Ok(s) => s,
        Err(err) => {
            let (matched_session_id, orca_session_id, conversation_url, tab_action, note) =
                match resolved {
                    ResolvedShowTarget::Url {
                        matched_session_id,
                        orca_session_id,
                        conversation_url,
                        ..
                    } => (
                        matched_session_id,
                        orca_session_id,
                        Some(conversation_url),
                        ShowChromeTabAction::None,
                        String::new(),
                    ),
                    ResolvedShowTarget::LiveTab {
                        matched_session_id,
                        orca_session_id,
                        url,
                        ..
                    } => (
                        matched_session_id,
                        orca_session_id,
                        Some(url),
                        ShowChromeTabAction::None,
                        String::new(),
                    ),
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
                    ResolvedShowTarget::NoTarget => {
                        (None, None, None, ShowChromeTabAction::None, String::new())
                    }
                };
            let message = if note.is_empty() {
                err
            } else {
                format!("{} ({})", err, note)
            };
            return ShowChromeResult {
                ok: false,
                window_shown: false,
                foreground_verified: false,
                resolved_from,
                active_provider,
                matched_session_id,
                orca_session_id,
                conversation_url,
                tab_action,
                message,
            };
        }
    };

    // 3. Activate or open the target CDP tab on the already-visible Chrome window
    let (matched_session_id, orca_session_id, conversation_url, tab_action, tab_note) =
        match resolved {
            ResolvedShowTarget::Url {
                matched_session_id,
                orca_session_id,
                conversation_url,
                chat_id,
            } => {
                let cdp = CdpClient::new(args.cdp_url.clone());
                let env_max_tabs = std::env::var("GEMINI_WEB_ACP_MAX_OPEN_TABS")
                    .ok()
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .filter(|&v| v > 0);
                let max_open_tabs = resolve_max_open_tabs(None, env_max_tabs, &args.data_dir);
                let tab_store = ManagedTabStore::new(&args.data_dir);
                let session_key = matched_session_id
                    .as_deref()
                    .or(orca_session_id.as_deref())
                    .map(str::to_string)
                    .unwrap_or_else(|| match chat_id.as_deref() {
                        Some(cid) => format!("show-chrome:{}", cid),
                        None => "show-chrome".to_string(),
                    });
                match activate_or_open_cdp_tab_managed(
                    &cdp,
                    &conversation_url,
                    chat_id.as_deref(),
                    &session_key,
                    &tab_store,
                    max_open_tabs,
                )
                .await
                {
                    Ok((action, _target_id)) => {
                        let note = match action {
                            ShowChromeTabAction::Activated => {
                                format!("Activated existing tab for {}", conversation_url)
                            }
                            ShowChromeTabAction::Opened => {
                                format!("Opened tab for {}", conversation_url)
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
            ResolvedShowTarget::LiveTab {
                matched_session_id,
                orca_session_id,
                target_id,
                url,
                ws_url,
            } => {
                let cdp = CdpClient::new(args.cdp_url.clone());
                let default_ws = cdp.default_page_ws_url(&target_id);
                let effective_ws = ws_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&default_ws);
                match cdp.focus_tab(&target_id, Some(effective_ws)).await {
                    Ok(()) => {
                        let tab_store = ManagedTabStore::new(&args.data_dir);
                        let session_key = matched_session_id
                            .as_deref()
                            .or(orca_session_id.as_deref())
                            .unwrap_or("show-chrome-live");
                        let _ = tab_store.touch_or_register_idle(&target_id, session_key, &url, None);
                        (
                            matched_session_id,
                            orca_session_id,
                            Some(url.clone()),
                            ShowChromeTabAction::ActivatedLiveTurn,
                            format!("Activated live in-progress turn tab {} ({})", target_id, url),
                        )
                    }
                    Err(e) => (
                        matched_session_id,
                        orca_session_id,
                        Some(url),
                        ShowChromeTabAction::None,
                        format!("Live turn tab switch skipped (CDP error: {})", e),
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

    // 4. Final verified foreground raise after CDP tab activation so Chrome reliably stays in front of Orca
    let foreground_verified = raise_chrome_windows_foreground(&summary.matched_pids);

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
        foreground_verified,
        resolved_from,
        active_provider,
        matched_session_id,
        orca_session_id,
        conversation_url,
        tab_action,
        message,
    }
}

#[cfg(all(test, windows, target_pointer_width = "64"))]
mod win32_abi_tests {
    #[test]
    fn win32_input_struct_matches_x64_abi() {
        assert_eq!(super::win32::win32_input_struct_size(), 40);
    }
}
