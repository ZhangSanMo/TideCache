use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, CloseHandle, COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, ShellExecuteW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GetCursorPos,
    GetMessageW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, KillTimer,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, ShowWindow, TrackPopupMenu, TranslateMessage, HICON, ICONINFO, MF_DISABLED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_RESTORE, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_ENDSESSION,
    WM_LBUTTONDBLCLK, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

use crate::engine::{tray_color_for_snapshot, ReadyHandle, TrayHealthColor};
use crate::sync_root::to_wide;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const TIMER_REFRESH_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;

const IDM_STATUS: usize = 1001;
const IDM_OPEN_UI: usize = 1002;
const IDM_TOGGLE_MODE: usize = 1012;
const IDM_SYNC_NOW: usize = 1003;
const IDM_RECLAIM_NOW: usize = 1004;
const IDM_RELOAD_RULES: usize = 1005;
const IDM_OPEN_SYNC_ROOT: usize = 1006;
const IDM_OPEN_CONFIG: usize = 1007;
const IDM_OPEN_LOGS: usize = 1008;
const IDM_TOGGLE_LANG: usize = 1009;
const IDM_RESTART: usize = 1010;
const IDM_QUIT: usize = 1011;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayExitReason {
    Quit,
    Restart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrayLang {
    En,
    Zh,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SharedUiPrefs {
    lang: TrayLang,
}

fn ui_prefs_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("ui_prefs.json")
}

impl TrayLang {
    pub fn load() -> Self {
        let p = ui_prefs_path();
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Ok(prefs) = serde_json::from_str::<SharedUiPrefs>(&raw) {
                return prefs.lang;
            }
        }
        if let Ok(env_lang) = std::env::var("LANG").or_else(|_| std::env::var("LC_ALL")) {
            if env_lang.to_ascii_lowercase().starts_with("en") {
                return Self::En;
            }
        }
        Self::Zh
    }

    pub fn save(self) {
        let p = ui_prefs_path();
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&SharedUiPrefs { lang: self }) {
            let _ = std::fs::write(p, json);
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::En => Self::Zh,
            Self::Zh => Self::En,
        }
    }

    pub fn tr(self, en: &'static str, zh: &'static str) -> &'static str {
        match self {
            Self::En => en,
            Self::Zh => zh,
        }
    }

    pub fn health_label(self, health: &str) -> &'static str {
        match (self, health) {
            (Self::En, "healthy") => "healthy",
            (Self::En, "degraded") => "degraded",
            (Self::En, _) => "offline",
            (Self::Zh, "healthy") => "健康",
            (Self::Zh, "degraded") => "降级",
            (Self::Zh, _) => "离线",
        }
    }
}

struct TrayState {
    ready: ReadyHandle,
    config_path: Option<PathBuf>,
    shutdown_flag: Arc<AtomicBool>,
    engine_handle: Option<JoinHandle<Result<String>>>,
    icon_green: HICON,
    icon_amber: HICON,
    icon_red: HICON,
    current_color: TrayHealthColor,
    taskbar_created_msg: u32,
    lang: TrayLang,
    tick_count: u32,
    quitting: bool,
    exit_reason: TrayExitReason,
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
}

fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn lerp_u8(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

/// Render a crisp 32x32 anti-aliased TideCache tray icon (4x4 supersampled):
/// sleek dark-slate rounded-square badge with twin SSD/HDD tier bars + subtle corner status dot.
fn create_solid_dot_icon(sr: u8, sg: u8, sb: u8) -> HICON {
    const SIZE: i32 = 32;
    const SS: i32 = 4; // 4x4 supersampling for silky edges
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: SIZE,
        biHeight: -SIZE, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    unsafe {
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP = match CreateDIBSection(
            None,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        ) {
            Ok(h) => h,
            Err(_) => return HICON::default(),
        };

        if !bits.is_null() {
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
            let inv_ss = 1.0 / (SS as f32);
            let inv_samples = 1.0 / ((SS * SS) as f32);

            for y in 0..SIZE {
                for x in 0..SIZE {
                    let mut ar = 0.0f32;
                    let mut ag = 0.0f32;
                    let mut ab = 0.0f32;
                    let mut aa = 0.0f32;

                    for sy in 0..SS {
                        for sx in 0..SS {
                            let fx = x as f32 + (sx as f32 + 0.5) * inv_ss;
                            let fy = y as f32 + (sy as f32 + 0.5) * inv_ss;

                            // Badge rounded square: [1..29, 1..29] leaving breathing room for status dot
                            let badge_d = rounded_rect_sdf(fx, fy, 15.0, 15.5, 13.0, 13.0, 6.2);
                            let mut pr = 0.0f32;
                            let mut pg = 0.0f32;
                            let mut pb = 0.0f32;
                            let mut pa = 0.0f32;

                            if badge_d <= 0.0 {
                                let t = ((fy - 2.5) / 26.0).clamp(0.0, 1.0);
                                // Deep slate-ocean gradient (#253447 -> #141D29)
                                pr = lerp_u8(37.0, 20.0, t);
                                pg = lerp_u8(52.0, 29.0, t);
                                pb = lerp_u8(71.0, 41.0, t);
                                pa = 1.0;

                                // Subtle top-edge specular rim
                                if badge_d > -1.15 && fy < 16.0 {
                                    let rim = 0.14;
                                    pr = lerp_u8(pr, 255.0, rim);
                                    pg = lerp_u8(pg, 255.0, rim);
                                    pb = lerp_u8(pb, 255.0, rim);
                                }

                                // Top tier bar (SSD hot cache — crisp sky blue #60A5FA)
                                let wave_top = rounded_rect_sdf(fx, fy, 15.0, 11.8, 7.6, 2.1, 2.0);
                                if wave_top <= 0.0 {
                                    pr = 96.0;
                                    pg = 165.0;
                                    pb = 250.0;
                                }

                                // Bottom tier bar (HDD cold store — cool white/silver #E2E8F0)
                                let wave_bot = rounded_rect_sdf(fx, fy, 15.0, 19.2, 7.6, 2.1, 2.0);
                                if wave_bot <= 0.0 {
                                    pr = 226.0;
                                    pg = 232.0;
                                    pb = 240.0;
                                }
                            }

                            // Status indicator dot at bottom-right with crisp dark cutout halo
                            let dot_dist = (fx - 25.0).hypot(fy - 25.0);
                            if dot_dist <= 6.2 {
                                // Cutout halo blends cleanly against any taskbar background
                                pr = 15.0;
                                pg = 23.0;
                                pb = 42.0;
                                pa = 1.0;
                            }
                            if dot_dist <= 4.35 {
                                pr = sr as f32;
                                pg = sg as f32;
                                pb = sb as f32;
                                pa = 1.0;
                            }

                            ar += pr * pa;
                            ag += pg * pa;
                            ab += pb * pa;
                            aa += pa;
                        }
                    }

                    let fa = (aa * inv_samples).clamp(0.0, 1.0);
                    let (fr, fg, fb) = if aa > 0.0001 {
                        (
                            (ar / aa).clamp(0.0, 255.0) as u8,
                            (ag / aa).clamp(0.0, 255.0) as u8,
                            (ab / aa).clamp(0.0, 255.0) as u8,
                        )
                    } else {
                        (0, 0, 0)
                    };
                    let ia = (fa * 255.0).round() as u8;
                    pixels[(y * SIZE + x) as usize] =
                        ((ia as u32) << 24) | ((fr as u32) << 16) | ((fg as u32) << 8) | (fb as u32);
                }
            }
        }

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info).unwrap_or_default();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        let _ = COLORREF(0);
        icon
    }
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    buf.fill(0);
    for (dst, src) in buf.iter_mut().take(127).zip(text.encode_utf16()) {
        *dst = src;
    }
}

fn status_summary_line(st: &TrayState, lang: TrayLang) -> String {
    let s = st.ready.status_provider.snapshot();
    let used_gb = s.estimated_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let max_gb = s.max_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let tbw_gb = s.tbw_today_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let lim_gb = s.tbw_daily_limit_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let health = lang.health_label(&s.cold_store_health);
    let mode_tag = match (lang, s.entry_mode.as_str()) {
        (TrayLang::Zh, "cold") => "[冷盘] ",
        (TrayLang::Zh, "hot") => "[热盘] ",
        (TrayLang::En, "cold") => "[Cold] ",
        (TrayLang::En, "hot") => "[Hot] ",
        _ => "",
    };
    if s.max_cache_bytes > 0 && s.tbw_daily_limit_bytes > 0 {
        match lang {
            TrayLang::Zh => format!(
                "TideCache {}: 缓存 {:.2}/{:.1} GB · TBW {:.2}/{:.1} GB",
                mode_tag.trim(), used_gb, max_gb, tbw_gb, lim_gb
            ),
            TrayLang::En => format!(
                "TideCache {}: {:.2}/{:.1} GB · TBW {:.2}/{:.1} GB",
                mode_tag.trim(), used_gb, max_gb, tbw_gb, lim_gb
            ),
        }
    } else if s.max_cache_bytes > 0 {
        match lang {
            TrayLang::Zh => format!("TideCache {}: 缓存 {:.2}/{:.1} GB · {}", mode_tag.trim(), used_gb, max_gb, health),
            TrayLang::En => format!("TideCache {}: {:.2}/{:.1} GB · {}", mode_tag.trim(), used_gb, max_gb, health),
        }
    } else {
        match lang {
            TrayLang::Zh => format!("TideCache {}: 缓存 {:.2} GB · {}", mode_tag.trim(), used_gb, health),
            TrayLang::En => format!("TideCache {}: {:.2} GB · {}", mode_tag.trim(), used_gb, health),
        }
    }
}

fn pick_icon(st: &TrayState, color: TrayHealthColor) -> HICON {
    match color {
        TrayHealthColor::Green => st.icon_green,
        TrayHealthColor::Amber => st.icon_amber,
        TrayHealthColor::Red => st.icon_red,
    }
}

unsafe fn add_tray_icon(hwnd: HWND, st: &TrayState) {
    let snap = st.ready.status_provider.snapshot();
    let color = tray_color_for_snapshot(&snap);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: pick_icon(st, color),
        ..Default::default()
    };
    fill_tip(&mut nid.szTip, &status_summary_line(st, st.lang));
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn update_tray_icon(hwnd: HWND, st: &mut TrayState) {
    let snap = st.ready.status_provider.snapshot();
    let color = tray_color_for_snapshot(&snap);
    st.current_color = color;
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_TIP,
        hIcon: pick_icon(st, color),
        ..Default::default()
    };
    fill_tip(&mut nid.szTip, &status_summary_line(st, st.lang));
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

fn open_path_shell(path: &Path) {
    let op = to_wide("open");
    let target = to_wide(path.as_os_str());
    unsafe {
        let _ = ShellExecuteW(
            HWND::default(),
            PCWSTR(op.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn is_dashboard_exe_path(exe_path: &str) -> bool {
    Path::new(exe_path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("tidecache-ui.exe"))
        .unwrap_or(false)
}

unsafe fn is_pid_dashboard_ui(pid: u32) -> bool {
    let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return false;
    };
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        proc_handle,
        PROCESS_NAME_WIN32,
        windows::core::PWSTR(buf.as_mut_ptr()),
        &mut len,
    );
    let _ = CloseHandle(proc_handle);
    if ok.is_err() || len == 0 {
        return false;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    is_dashboard_exe_path(&path)
}

unsafe extern "system" fn find_dashboard_wnd_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == std::process::id() || !is_pid_dashboard_ui(pid) {
        return BOOL(1);
    }
    let mut buf = [0u16; 128];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len > 0 {
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title.starts_with("TideCache") {
            let slot = &mut *(lparam.0 as *mut Option<HWND>);
            *slot = Some(hwnd);
            return BOOL(0);
        }
    }
    BOOL(1)
}

fn focus_existing_dashboard_ui() -> bool {
    unsafe {
        let mut found: Option<HWND> = None;
        let _ = EnumWindows(
            Some(find_dashboard_wnd_cb),
            LPARAM(&mut found as *mut Option<HWND> as isize),
        );
        if let Some(hwnd) = found {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            return true;
        }
    }
    false
}

unsafe extern "system" fn close_dashboard_wnd_cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid != 0 && pid != std::process::id() && is_pid_dashboard_ui(pid) {
        let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    BOOL(1)
}

fn close_all_dashboard_ui_windows() {
    unsafe {
        let _ = EnumWindows(Some(close_dashboard_wnd_cb), LPARAM(0));
    }
}

pub fn launch_dashboard_ui(discovery_path: &Path) -> bool {
    if focus_existing_dashboard_ui() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let ui_exe = dir.join("tidecache-ui.exe");
    if !ui_exe.exists() {
        return false;
    }
    let _ = std::process::Command::new(&ui_exe)
        .arg("--discovery")
        .arg(discovery_path)
        .spawn();
    true
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let lang = TrayLang::load();
    let (summary, has_config, has_logs, entry_mode) = TRAY_STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            if st.lang != lang {
                st.lang = lang;
                update_tray_icon(hwnd, st);
            }
            let mode = st
                .ready
                .entry_controller
                .as_ref()
                .map(|ec| ec.mode());
            (
                status_summary_line(st, lang),
                st.config_path.is_some(),
                st.ready.log_dir.is_some(),
                mode,
            )
        } else {
            ("TideCache".to_string(), false, false, None)
        }
    });

    let add = |id: usize, text: &str, disabled: bool| {
        let w = to_wide(text);
        let flags = if disabled {
            MF_STRING | MF_DISABLED | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
    };

    add(IDM_STATUS, &summary, true);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_OPEN_UI, lang.tr("Open Dashboard", "打开控制台"), false);
    if let Some(mode) = entry_mode {
        let mode_label = match mode {
            crate::entry::EntryMode::Cold => lang.tr(
                "Mode: Cold (HDD) — Switch to Hot (SSD)",
                "模式：冷盘直通 (HDD) — 切换为热缓存 (SSD)",
            ),
            crate::entry::EntryMode::Hot => lang.tr(
                "Mode: Hot (SSD) — Switch to Cold (HDD)",
                "模式：热缓存 (SSD) — 切换为冷盘直通 (HDD)",
            ),
        };
        add(IDM_TOGGLE_MODE, mode_label, false);
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_SYNC_NOW, lang.tr("Sync Now", "立即同步"), false);
    add(IDM_RECLAIM_NOW, lang.tr("Reclaim Space", "回收缓存空间"), false);
    add(IDM_RELOAD_RULES, lang.tr("Reload Rules", "重载缓存规则"), false);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_OPEN_SYNC_ROOT, lang.tr("Open Sync Root", "打开挂载目录"), false);
    add(
        IDM_OPEN_CONFIG,
        lang.tr("Open Config File", "打开配置文件"),
        !has_config,
    );
    add(
        IDM_OPEN_LOGS,
        lang.tr("Open Log Folder", "打开日志目录"),
        !has_logs,
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(
        IDM_TOGGLE_LANG,
        lang.tr("Language: 切换为中文", "语言: Switch to English"),
        false,
    );
    add(IDM_RESTART, lang.tr("Restart Service", "重启服务"), false);
    add(IDM_QUIT, lang.tr("Quit Safely", "安全退出"), false);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
}

unsafe fn perform_graceful_shutdown(hwnd: HWND, is_os_endsession: bool) {
    let (handle, lang, should_close_ui) = TRAY_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some(ref mut st) = *borrow {
            if st.quitting {
                return (None, st.lang, false);
            }
            st.quitting = true;
            st.shutdown_flag.store(true, Ordering::SeqCst);
            let close_ui = is_os_endsession || st.exit_reason != TrayExitReason::Restart;
            return (st.engine_handle.take(), st.lang, close_ui);
        }
        (None, TrayLang::Zh, is_os_endsession)
    });

    if let Some(h) = handle {
        if is_os_endsession {
            let reason = to_wide(lang.tr(
                "TideCache is flushing cached writes safely to HDD...",
                "TideCache 正在将缓存修改安全刷新到冷盘...",
            ));
            let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr()));
        }
        let _ = h.join();
        if is_os_endsession {
            let _ = ShutdownBlockReasonDestroy(hwnd);
        }
    }
    if should_close_ui {
        // Close UI windows only after the engine finishes flushing dirty writes,
        // so the dashboard can display its "shutting down / flushing..." toast first.
        close_all_dashboard_ui_windows();
    }
    let _ = KillTimer(hwnd, TIMER_REFRESH_ID);
    remove_tray_icon(hwnd);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = TRAY_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|s| s.taskbar_created_msg)
            .unwrap_or(0)
    });
    if taskbar_created != 0 && msg == taskbar_created {
        TRAY_STATE.with(|cell| {
            if let Some(ref st) = *cell.borrow() {
                add_tray_icon(hwnd, st);
            }
        });
        return LRESULT(0);
    }

    match msg {
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                show_context_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                TRAY_STATE.with(|cell| {
                    if let Some(ref st) = *cell.borrow() {
                        if !launch_dashboard_ui(&st.ready.discovery_path) {
                            open_path_shell(&st.ready.sync_root);
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                IDM_OPEN_UI => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            if !launch_dashboard_ui(&st.ready.discovery_path) {
                                open_path_shell(&st.ready.sync_root);
                            }
                        }
                    });
                }
                IDM_TOGGLE_MODE => {
                    let ctrl_opt = TRAY_STATE.with(|cell| {
                        cell.borrow()
                            .as_ref()
                            .and_then(|st| st.ready.entry_controller.clone())
                    });
                    if let Some(ctrl) = ctrl_opt {
                        let target = match ctrl.mode() {
                            crate::entry::EntryMode::Cold => crate::entry::EntryMode::Hot,
                            crate::entry::EntryMode::Hot => crate::entry::EntryMode::Cold,
                        };
                        std::thread::spawn(move || {
                            if let Err(e) = ctrl.set_mode(target, false) {
                                crate::tc_warn!("TRAY", "toggle entry mode failed: {:#}", e);
                            }
                        });
                    }
                }
                IDM_SYNC_NOW => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            st.ready.metrics.trigger_reconcile();
                        }
                    });
                }
                IDM_RECLAIM_NOW => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            st.ready.metrics.trigger_evict();
                        }
                    });
                }
                IDM_RELOAD_RULES => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            st.ready.metrics.trigger_reload_rules();
                        }
                    });
                }
                IDM_OPEN_SYNC_ROOT => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            open_path_shell(&st.ready.sync_root);
                        }
                    });
                }
                IDM_OPEN_CONFIG => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            if let Some(ref cp) = st.config_path {
                                open_path_shell(cp);
                            }
                        }
                    });
                }
                IDM_OPEN_LOGS => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref st) = *cell.borrow() {
                            if let Some(ref ld) = st.ready.log_dir {
                                open_path_shell(ld);
                            }
                        }
                    });
                }
                IDM_TOGGLE_LANG => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref mut st) = *cell.borrow_mut() {
                            st.lang = st.lang.toggle();
                            st.lang.save();
                            update_tray_icon(hwnd, st);
                        }
                    });
                }
                IDM_RESTART => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref mut st) = *cell.borrow_mut() {
                            st.exit_reason = TrayExitReason::Restart;
                        }
                    });
                    perform_graceful_shutdown(hwnd, false);
                    let _ = DestroyWindow(hwnd);
                }
                IDM_QUIT => {
                    TRAY_STATE.with(|cell| {
                        if let Some(ref mut st) = *cell.borrow_mut() {
                            st.exit_reason = TrayExitReason::Quit;
                        }
                    });
                    perform_graceful_shutdown(hwnd, false);
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_REFRESH_ID {
                let engine_exiting = TRAY_STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        if st.quitting {
                            return false;
                        }
                        let shutdown_req = st.ready.metrics.pending_shutdown.load(Ordering::SeqCst);
                        let finished = st
                            .engine_handle
                            .as_ref()
                            .map(|h| h.is_finished())
                            .unwrap_or(true);
                        if shutdown_req || finished {
                            st.exit_reason = if st.ready.metrics.restart_requested() {
                                TrayExitReason::Restart
                            } else {
                                TrayExitReason::Quit
                            };
                            return true;
                        }
                        st.tick_count = st.tick_count.wrapping_add(1);
                        let disk_lang = TrayLang::load();
                        if disk_lang != st.lang || st.tick_count % 4 == 0 {
                            st.lang = disk_lang;
                            update_tray_icon(hwnd, st);
                        }
                    }
                    false
                });
                if engine_exiting {
                    perform_graceful_shutdown(hwnd, false);
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            // Register shutdown block reason early so Windows waits for dirty writeback drain.
            let lang = TrayLang::load();
            let reason = to_wide(lang.tr(
                "TideCache is flushing cached writes safely to HDD...",
                "TideCache 正在将缓存修改安全刷新到冷盘...",
            ));
            let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr()));
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                perform_graceful_shutdown(hwnd, true);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            perform_graceful_shutdown(hwnd, false);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_tray_loop(
    ready: ReadyHandle,
    config_path: Option<PathBuf>,
    shutdown_flag: Arc<AtomicBool>,
    engine_handle: JoinHandle<Result<String>>,
) -> Result<TrayExitReason> {
    let mut exit_reason = TrayExitReason::Quit;
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class_name = to_wide("TideCacheTrayWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let title = to_wide("TideCache");
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .context("failed to create TideCache hidden tray window")?;

        let taskbar_msg_name = to_wide("TaskbarCreated");
        let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr()));

        let icon_green = create_solid_dot_icon(34, 197, 94);  // #22C55E emerald
        let icon_amber = create_solid_dot_icon(245, 158, 11); // #F59E0B warm amber
        let icon_red = create_solid_dot_icon(239, 68, 68);    // #EF4444 coral red

        let state = TrayState {
            ready,
            config_path,
            shutdown_flag,
            engine_handle: Some(engine_handle),
            icon_green,
            icon_amber,
            icon_red,
            current_color: TrayHealthColor::Green,
            taskbar_created_msg,
            lang: TrayLang::load(),
            tick_count: 0,
            quitting: false,
            exit_reason: TrayExitReason::Quit,
        };
        add_tray_icon(hwnd, &state);
        TRAY_STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

        let _ = SetTimer(hwnd, TIMER_REFRESH_ID, 500, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Cleanup icons and capture exit reason
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().take() {
                exit_reason = st.exit_reason;
                let _ = DestroyIcon(st.icon_green);
                let _ = DestroyIcon(st.icon_amber);
                let _ = DestroyIcon(st.icon_red);
            }
        });
    }
    Ok(exit_reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tray_lang_shared_json_and_toggle() {
        let json_zh = serde_json::to_string(&SharedUiPrefs { lang: TrayLang::Zh }).unwrap();
        assert_eq!(json_zh, r#"{"lang":"zh"}"#);
        let parsed_zh: SharedUiPrefs = serde_json::from_str(&json_zh).unwrap();
        assert_eq!(parsed_zh.lang, TrayLang::Zh);

        let json_en = serde_json::to_string(&SharedUiPrefs { lang: TrayLang::En }).unwrap();
        assert_eq!(json_en, r#"{"lang":"en"}"#);
        let parsed_en: SharedUiPrefs = serde_json::from_str(&json_en).unwrap();
        assert_eq!(parsed_en.lang, TrayLang::En);

        assert_eq!(TrayLang::Zh.toggle(), TrayLang::En);
        assert_eq!(TrayLang::En.toggle(), TrayLang::Zh);
        assert_eq!(TrayLang::Zh.health_label("healthy"), "健康");
        assert_eq!(TrayLang::En.health_label("healthy"), "healthy");
        assert_eq!(TrayLang::Zh.health_label("degraded"), "降级");
        assert_eq!(TrayLang::En.health_label("unreachable"), "offline");
    }
}
