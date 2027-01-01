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
    Shell_NotifyIconW, ShellExecuteW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, GetCursorPos,
    GetMessageW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, KillTimer,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, ShowWindow, TrackPopupMenu, TranslateMessage, HICON, ICONINFO, MF_CHECKED,
    MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_RESTORE, SW_SHOWNORMAL,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

use crate::engine::{tray_color_for_snapshot, ReadyHandle, TrayHealthColor};
use crate::sync_root::to_wide;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const TIMER_REFRESH_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;

const IDM_STATUS: usize = 1001;
const IDM_OPEN_UI: usize = 1002;
const IDM_POLICY_AUTO: usize = 1012;
const IDM_POLICY_HOT: usize = 1013;
const IDM_POLICY_COLD: usize = 1014;
const IDM_SYNC_NOW: usize = 1003;
const IDM_RECLAIM_NOW: usize = 1004;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayTierVisual {
    Classic,
    AutoCold,
    AutoHot,
    LockedCold,
    LockedHot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrayIconKey {
    health: TrayHealthColor,
    tier: TrayTierVisual,
}

struct TrayState {
    ready: ReadyHandle,
    config_path: Option<PathBuf>,
    shutdown_flag: Arc<AtomicBool>,
    engine_handle: Option<JoinHandle<Result<String>>>,
    current_icon: HICON,
    current_icon_key: TrayIconKey,
    last_tip: String,
    taskbar_created_msg: u32,
    lang: TrayLang,
    tick_count: u32,
    last_write_alert_seq: u64,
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

fn icon_key_for_snapshot(snap: &crate::ipc::StatusSnapshot) -> TrayIconKey {
    let mut health = tray_color_for_snapshot(snap);
    if (snap.entry_dirty_blocked || !snap.entry_switching.is_empty())
        && health == TrayHealthColor::Green
    {
        health = TrayHealthColor::Amber;
    }
    let tier = if snap.entry_path.is_empty() {
        TrayTierVisual::Classic
    } else {
        match (snap.entry_policy.as_str(), snap.entry_mode.as_str()) {
            ("manual_hot", _) => TrayTierVisual::LockedHot,
            ("manual_cold", _) => TrayTierVisual::LockedCold,
            (_, "hot") => TrayTierVisual::AutoHot,
            _ => TrayTierVisual::AutoCold,
        }
    };
    TrayIconKey { health, tier }
}

/// Render a crisp 32x32 anti-aliased TideCache tray icon (4x4 supersampled):
/// - Hot (SSD): top SSD tier bar glows vivid flame-orange (#FB923C), bottom HDD bar dimmed
/// - Cold (HDD 0-TBW): bottom HDD tier bar glows cool ice-cyan (#38BDF8), top SSD bar dimmed
/// - Locked (ManualHot / ManualCold): adds a crisp gold/white lock badge at top-right
/// - Bottom-right status dot reflects health (emerald / amber / coral red).
fn create_tray_icon(key: TrayIconKey) -> HICON {
    let (sr, sg, sb): (u8, u8, u8) = match key.health {
        TrayHealthColor::Green => (34, 197, 94),   // #22C55E emerald
        TrayHealthColor::Amber => (245, 158, 11),  // #F59E0B warm amber
        TrayHealthColor::Red => (239, 68, 68),     // #EF4444 coral red
    };
    let is_locked = matches!(
        key.tier,
        TrayTierVisual::LockedCold | TrayTierVisual::LockedHot
    );
    let (top_rgb, bot_rgb, bg_top, bg_bot) = match key.tier {
        TrayTierVisual::Classic => (
            (96.0f32, 165.0f32, 250.0f32),  // #60A5FA sky blue
            (226.0f32, 232.0f32, 240.0f32), // #E2E8F0 silver
            (37.0f32, 52.0f32, 71.0f32),
            (20.0f32, 29.0f32, 41.0f32),
        ),
        TrayTierVisual::AutoHot | TrayTierVisual::LockedHot => (
            (251.0f32, 146.0f32, 60.0f32),  // #FB923C vivid warm orange (Hot SSD)
            (71.0f32, 85.0f32, 105.0f32),   // #475569 muted slate (idle HDD)
            (54.0f32, 40.0f32, 52.0f32),    // warm dark indigo-plum tint
            (24.0f32, 22.0f32, 34.0f32),
        ),
        TrayTierVisual::AutoCold | TrayTierVisual::LockedCold => (
            (71.0f32, 85.0f32, 105.0f32),   // #475569 muted slate (idle SSD)
            (56.0f32, 189.0f32, 248.0f32),  // #38BDF8 crisp ice-cyan (Cold HDD)
            (28.0f32, 48.0f32, 68.0f32),    // cool deep ocean-slate tint
            (15.0f32, 26.0f32, 40.0f32),
        ),
    };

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

                            // Badge rounded square: [1..29, 1..29] leaving breathing room for corner badges
                            let badge_d = rounded_rect_sdf(fx, fy, 15.0, 15.5, 13.0, 13.0, 6.2);
                            let mut pr = 0.0f32;
                            let mut pg = 0.0f32;
                            let mut pb = 0.0f32;
                            let mut pa = 0.0f32;

                            if badge_d <= 0.0 {
                                let t = ((fy - 2.5) / 26.0).clamp(0.0, 1.0);
                                pr = lerp_u8(bg_top.0, bg_bot.0, t);
                                pg = lerp_u8(bg_top.1, bg_bot.1, t);
                                pb = lerp_u8(bg_top.2, bg_bot.2, t);
                                pa = 1.0;

                                // Subtle top-edge specular rim (or gold lock rim when manually locked)
                                if is_locked && badge_d > -1.55 {
                                    pr = lerp_u8(pr, 250.0, 0.72);
                                    pg = lerp_u8(pg, 204.0, 0.72);
                                    pb = lerp_u8(pb, 21.0, 0.72);
                                } else if badge_d > -1.15 && fy < 16.0 {
                                    let rim = 0.14;
                                    pr = lerp_u8(pr, 255.0, rim);
                                    pg = lerp_u8(pg, 255.0, rim);
                                    pb = lerp_u8(pb, 255.0, rim);
                                }

                                // Top tier bar (SSD hot cache)
                                let wave_top = rounded_rect_sdf(fx, fy, 15.0, 11.6, 7.8, 2.3, 2.0);
                                if wave_top <= 0.0 {
                                    pr = top_rgb.0;
                                    pg = top_rgb.1;
                                    pb = top_rgb.2;
                                }

                                // Bottom tier bar (HDD cold store)
                                let wave_bot = rounded_rect_sdf(fx, fy, 15.0, 19.4, 7.8, 2.3, 2.0);
                                if wave_bot <= 0.0 {
                                    pr = bot_rgb.0;
                                    pg = bot_rgb.1;
                                    pb = bot_rgb.2;
                                }
                            }

                            // Top-right gold lock badge when manually locked (ManualHot / ManualCold)
                            if is_locked {
                                let lock_dist = (fx - 25.5).hypot(fy - 6.5);
                                if lock_dist <= 5.2 {
                                    pr = 15.0;
                                    pg = 23.0;
                                    pb = 42.0;
                                    pa = 1.0;
                                }
                                if lock_dist <= 3.6 {
                                    pr = 250.0; // #FACC15 crisp gold lock dot
                                    pg = 204.0;
                                    pb = 21.0;
                                    pa = 1.0;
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

fn fill_wide_slice(buf: &mut [u16], text: &str) {
    buf.fill(0);
    let max = buf.len().saturating_sub(1);
    for (dst, src) in buf.iter_mut().take(max).zip(text.encode_utf16()) {
        *dst = src;
    }
}

fn show_tray_warning_balloon(hwnd_raw: isize, title: &str, body: &str) {
    if hwnd_raw == 0 {
        return;
    }
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(hwnd_raw as *mut _),
        uID: TRAY_ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_WARNING,
        ..Default::default()
    };
    fill_wide_slice(&mut nid.szInfoTitle, title);
    fill_wide_slice(&mut nid.szInfo, body);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn format_entry_state_tag(s: &crate::ipc::StatusSnapshot, lang: TrayLang) -> String {
    if s.entry_path.is_empty() {
        return String::new();
    }
    if s.entry_switching == "to_hot" {
        return lang
            .tr("[Switching -> Hot...]", "[正在对齐切热盘...]")
            .to_string();
    }
    if s.entry_switching == "to_cold" {
        return lang
            .tr("[Switching -> Cold...]", "[正在刷盘切冷盘...]")
            .to_string();
    }
    match (lang, s.entry_policy.as_str(), s.entry_mode.as_str()) {
        (TrayLang::Zh, "manual_hot", _) => "[锁定热盘]".to_string(),
        (TrayLang::Zh, "manual_cold", _) => "[锁定冷盘]".to_string(),
        (TrayLang::Zh, _, "hot") => {
            if s.entry_active_pids > 0 {
                format!("[自动·热盘·{}进程]", s.entry_active_pids)
            } else if let Some(sec) = s.entry_cooldown_secs {
                format!("[自动·热盘·{}s回冷]", sec)
            } else {
                "[自动·热盘]".to_string()
            }
        }
        (TrayLang::Zh, _, _) => "[自动·冷盘]".to_string(),
        (TrayLang::En, "manual_hot", _) => "[Locked Hot]".to_string(),
        (TrayLang::En, "manual_cold", _) => "[Locked Cold]".to_string(),
        (TrayLang::En, _, "hot") => {
            if s.entry_active_pids > 0 {
                format!("[Auto·Hot·{}pid]", s.entry_active_pids)
            } else if let Some(sec) = s.entry_cooldown_secs {
                format!("[Auto·Hot·{}s]", sec)
            } else {
                "[Auto·Hot]".to_string()
            }
        }
        (TrayLang::En, _, _) => "[Auto·Cold]".to_string(),
    }
}

fn status_summary_line_from_snap(s: &crate::ipc::StatusSnapshot, lang: TrayLang) -> String {
    let used_gb = s.estimated_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let max_gb = s.max_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let tbw_gb = s.tbw_today_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let health = lang.health_label(&s.cold_store_health);
    let tag = format_entry_state_tag(s, lang);
    let prefix = if tag.is_empty() {
        "TideCache".to_string()
    } else {
        format!("TideCache {}", tag)
    };
    let dirty_suffix = if s.entry_dirty_blocked {
        lang.tr(" · Dirty locked", " · 脏文件锁定")
    } else {
        ""
    };
    if s.max_cache_bytes > 0 && s.tbw_today_bytes > 0 {
        match lang {
            TrayLang::Zh => format!(
                "{}: 缓存 {:.2}/{:.1} GB · 今日写入 {:.2} GB{}",
                prefix, used_gb, max_gb, tbw_gb, dirty_suffix
            ),
            TrayLang::En => format!(
                "{}: {:.2}/{:.1} GB · Today {:.2} GB{}",
                prefix, used_gb, max_gb, tbw_gb, dirty_suffix
            ),
        }
    } else if s.max_cache_bytes > 0 {
        match lang {
            TrayLang::Zh => format!(
                "{}: 缓存 {:.2}/{:.1} GB · {}{}",
                prefix, used_gb, max_gb, health, dirty_suffix
            ),
            TrayLang::En => format!(
                "{}: {:.2}/{:.1} GB · {}{}",
                prefix, used_gb, max_gb, health, dirty_suffix
            ),
        }
    } else {
        match lang {
            TrayLang::Zh => format!(
                "{}: 缓存 {:.2} GB · {}{}",
                prefix, used_gb, health, dirty_suffix
            ),
            TrayLang::En => format!(
                "{}: {:.2} GB · {}{}",
                prefix, used_gb, health, dirty_suffix
            ),
        }
    }
}

unsafe fn add_tray_icon(hwnd: HWND, st: &mut TrayState) {
    let snap = st.ready.status_provider.snapshot();
    let key = icon_key_for_snapshot(&snap);
    if key != st.current_icon_key {
        let new_icon = create_tray_icon(key);
        let old_icon = std::mem::replace(&mut st.current_icon, new_icon);
        let _ = DestroyIcon(old_icon);
        st.current_icon_key = key;
    }
    let tip = status_summary_line_from_snap(&snap, st.lang);
    st.last_tip = tip.clone();
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: st.current_icon,
        ..Default::default()
    };
    fill_tip(&mut nid.szTip, &tip);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn update_tray_icon(hwnd: HWND, st: &mut TrayState, force: bool) {
    let snap = st.ready.status_provider.snapshot();
    if let Some(ref alert) = snap.write_alert {
        if alert.seq > st.last_write_alert_seq {
            st.last_write_alert_seq = alert.seq;
            let mb = alert.current_bytes as f64 / (1024.0 * 1024.0);
            let title = st.lang.tr(
                "TideCache: Unusual Write Volume",
                "TideCache: 目录写入量异常偏高",
            );
            let body = match st.lang {
                TrayLang::Zh => {
                    if alert.baseline_bytes > 0 {
                        let base_mb = alert.baseline_bytes as f64 / (1024.0 * 1024.0);
                        format!(
                            "目录「{}」近期写入 {:.0} MB（平时约 {:.0} MB）。可打开面板选择“知道了”或“不再提示”。",
                            alert.dir, mb, base_mb
                        )
                    } else {
                        format!(
                            "目录「{}」近期写入 {:.0} MB，明显高于平时。可打开面板选择“知道了”或“不再提示”。",
                            alert.dir, mb
                        )
                    }
                }
                TrayLang::En => {
                    if alert.baseline_bytes > 0 {
                        let base_mb = alert.baseline_bytes as f64 / (1024.0 * 1024.0);
                        format!(
                            "Directory '{}' wrote {:.0} MB (usual ~{:.0} MB). Open Dashboard to dismiss or mute for this boot.",
                            alert.dir, mb, base_mb
                        )
                    } else {
                        format!(
                            "Directory '{}' wrote {:.0} MB, much higher than usual. Open Dashboard to dismiss or mute for this boot.",
                            alert.dir, mb
                        )
                    }
                }
            };
            show_tray_warning_balloon(hwnd.0 as isize, title, &body);
        }
    }
    let key = icon_key_for_snapshot(&snap);
    let tip = status_summary_line_from_snap(&snap, st.lang);
    if !force && key == st.current_icon_key && tip == st.last_tip {
        return;
    }
    if key != st.current_icon_key {
        let new_icon = create_tray_icon(key);
        let old_icon = std::mem::replace(&mut st.current_icon, new_icon);
        let _ = DestroyIcon(old_icon);
        st.current_icon_key = key;
    }
    st.last_tip = tip.clone();
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_TIP,
        hIcon: st.current_icon,
        ..Default::default()
    };
    fill_tip(&mut nid.szTip, &tip);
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
    let (summary, has_config, has_logs, entry_info) = TRAY_STATE.with(|cell| {
        if let Some(ref mut st) = *cell.borrow_mut() {
            if st.lang != lang {
                st.lang = lang;
                update_tray_icon(hwnd, st, true);
            }
            let snap = st.ready.status_provider.snapshot();
            let info = st.ready.entry_controller.as_ref().map(|ec| {
                (
                    ec.policy(),
                    ec.mode(),
                    ec.active_pid_count(),
                    ec.cooldown_remaining_secs(),
                    ec.switching_state(),
                )
            });
            (
                status_summary_line_from_snap(&snap, lang),
                st.config_path.is_some(),
                st.ready.log_dir.is_some(),
                info,
            )
        } else {
            ("TideCache".to_string(), false, false, None)
        }
    });

    let add = |id: usize, text: &str, disabled: bool, checked: bool| {
        let w = to_wide(text);
        let mut flags = MF_STRING;
        if disabled {
            flags |= MF_DISABLED | MF_GRAYED;
        }
        if checked {
            flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
    };

    add(IDM_STATUS, &summary, true, false);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_OPEN_UI, lang.tr("Open Dashboard", "打开控制台"), false, false);
    if let Some((policy, mode, pids, cooldown, switching)) = entry_info {
        let is_switching = !switching.is_empty();
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        if is_switching {
            let sw_label = if switching == "to_hot" {
                lang.tr("Switching -> Hot (aligning)...", "正在对齐切热盘，请稍候...")
            } else {
                lang.tr("Switching -> Cold (flushing)...", "正在刷盘切冷盘，请稍候...")
            };
            add(IDM_STATUS, sw_label, true, false);
        }
        let auto_label = match (lang, mode) {
            (TrayLang::Zh, crate::entry::EntryMode::Cold) => {
                "自动托管 (当前：冷盘直通 HDD)".to_string()
            }
            (TrayLang::Zh, crate::entry::EntryMode::Hot) => {
                if pids > 0 {
                    format!("自动托管 (当前：热盘加速 · {} 进程)", pids)
                } else if let Some(sec) = cooldown {
                    format!("自动托管 (当前：热盘 · {}s 后回冷)", sec)
                } else {
                    "自动托管 (当前：热盘加速 SSD)".to_string()
                }
            }
            (TrayLang::En, crate::entry::EntryMode::Cold) => {
                "Auto Manage (Now: Cold HDD)".to_string()
            }
            (TrayLang::En, crate::entry::EntryMode::Hot) => {
                if pids > 0 {
                    format!("Auto Manage (Now: Hot · {} active)", pids)
                } else if let Some(sec) = cooldown {
                    format!("Auto Manage (Now: Hot · {}s to Cold)", sec)
                } else {
                    "Auto Manage (Now: Hot SSD)".to_string()
                }
            }
        };
        add(
            IDM_POLICY_AUTO,
            &auto_label,
            is_switching,
            policy == crate::entry::EntryControlPolicy::Auto,
        );
        add(
            IDM_POLICY_HOT,
            lang.tr(
                "Lock Hot (SSD Cache · No Auto-Cold)",
                "锁定热盘 (SSD 加速 · 屏蔽自动回冷)",
            ),
            is_switching,
            policy == crate::entry::EntryControlPolicy::ManualHot,
        );
        add(
            IDM_POLICY_COLD,
            lang.tr(
                "Lock Cold (HDD 0-TBW · No Auto-Hot)",
                "锁定冷盘 (HDD 0-TBW · 屏蔽自动切热)",
            ),
            is_switching,
            policy == crate::entry::EntryControlPolicy::ManualCold,
        );
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_SYNC_NOW, lang.tr("Sync Now", "立即同步"), false, false);
    add(
        IDM_RECLAIM_NOW,
        lang.tr("Reclaim Space", "回收缓存空间"),
        false,
        false,
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(
        IDM_OPEN_SYNC_ROOT,
        lang.tr("Open Sync Root", "打开挂载目录"),
        false,
        false,
    );
    add(
        IDM_OPEN_CONFIG,
        lang.tr("Open Config File", "打开配置文件"),
        !has_config,
        false,
    );
    add(
        IDM_OPEN_LOGS,
        lang.tr("Open Log Folder", "打开日志目录"),
        !has_logs,
        false,
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(
        IDM_TOGGLE_LANG,
        lang.tr("Language: 切换为中文", "语言: Switch to English"),
        false,
        false,
    );
    add(
        IDM_RESTART,
        lang.tr("Restart Service", "重启服务"),
        false,
        false,
    );
    add(IDM_QUIT, lang.tr("Quit Safely", "安全退出"), false, false);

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
            if let Some(ref mut st) = *cell.borrow_mut() {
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
                IDM_POLICY_AUTO | IDM_POLICY_HOT | IDM_POLICY_COLD => {
                    let target_policy = match id {
                        IDM_POLICY_HOT => crate::entry::EntryControlPolicy::ManualHot,
                        IDM_POLICY_COLD => crate::entry::EntryControlPolicy::ManualCold,
                        _ => crate::entry::EntryControlPolicy::Auto,
                    };
                    let (ctrl_opt, lang) = TRAY_STATE.with(|cell| {
                        let b = cell.borrow();
                        let ctrl = b.as_ref().and_then(|st| st.ready.entry_controller.clone());
                        let l = b.as_ref().map(|st| st.lang).unwrap_or(TrayLang::Zh);
                        (ctrl, l)
                    });
                    if let Some(ctrl) = ctrl_opt {
                        let hwnd_raw = hwnd.0 as isize;
                        std::thread::spawn(move || match ctrl.set_policy(target_policy, false) {
                            Ok(crate::entry::EntrySwitchOutcome::DirtyBlocked {
                                dirty_pending,
                                ..
                            }) => {
                                let items = ctrl.blocked_items();
                                let detail = if items.is_empty() {
                                    String::new()
                                } else {
                                    format!(": {}", items.join(", "))
                                };
                                let title = lang.tr(
                                    "TideCache: Switch to Cold Blocked",
                                    "TideCache：无法切回冷盘",
                                );
                                let body = match lang {
                                    TrayLang::En => format!(
                                        "{} dirty file(s) are locked by an active app{}. Close the app or open Dashboard to force.",
                                        dirty_pending, detail
                                    ),
                                    TrayLang::Zh => format!(
                                        "有 {} 个脏文件被程序占用{}。请关闭程序后重试，或在控制台选择强制切换。",
                                        dirty_pending, detail
                                    ),
                                };
                                show_tray_warning_balloon(hwnd_raw, title, &body);
                            }
                            Ok(crate::entry::EntrySwitchOutcome::ActiveProcessBlocked {
                                active_pids,
                                sample_exes,
                                ..
                            }) => {
                                let detail = if sample_exes.is_empty() {
                                    String::new()
                                } else {
                                    format!(": {}", sample_exes.join(", "))
                                };
                                let title = lang.tr(
                                    "TideCache: Active App Running",
                                    "TideCache：检测到程序正在运行",
                                );
                                let body = match lang {
                                    TrayLang::En => format!(
                                        "Blocked Lock Cold: {} app(s) still running{}. Close them first or open Dashboard to force.",
                                        active_pids, detail
                                    ),
                                    TrayLang::Zh => format!(
                                        "已拦截锁定冷盘：仍有 {} 个程序运行中{}。建议先退出程序，或在控制台强制切换。",
                                        active_pids, detail
                                    ),
                                };
                                show_tray_warning_balloon(hwnd_raw, title, &body);
                            }
                            Ok(crate::entry::EntrySwitchOutcome::Busy { .. }) => {
                                let title = lang.tr(
                                    "TideCache: Switch In Progress",
                                    "TideCache：正在切换中",
                                );
                                let body = lang.tr(
                                    "Another Cold/Hot switch is already running. Please wait a moment.",
                                    "已有冷热切换正在执行，请等待当前切换完成。",
                                );
                                show_tray_warning_balloon(hwnd_raw, title, body);
                            }
                            Ok(_) => {}
                            Err(e) => {
                                crate::tc_warn!(
                                    "TRAY",
                                    "set entry policy ({}) failed: {:#}",
                                    target_policy.as_str(),
                                    e
                                );
                                let title = lang.tr(
                                    "TideCache: Mode Switch Failed",
                                    "TideCache：冷热切换失败",
                                );
                                let body = format!("{:#}", e);
                                show_tray_warning_balloon(hwnd_raw, title, &body);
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
                            update_tray_icon(hwnd, st, true);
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
                        let lang_changed = disk_lang != st.lang;
                        if lang_changed {
                            st.lang = disk_lang;
                        }
                        // Check icon key & tooltip on every 500ms tick so Cold/Hot/Lock/Countdown
                        // transitions reflect on the tray icon immediately (no-op if unchanged).
                        update_tray_icon(hwnd, st, lang_changed);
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

        let initial_snap = ready.status_provider.snapshot();
        let initial_key = icon_key_for_snapshot(&initial_snap);
        let initial_icon = create_tray_icon(initial_key);

        let mut state = TrayState {
            ready,
            config_path,
            shutdown_flag,
            engine_handle: Some(engine_handle),
            current_icon: initial_icon,
            current_icon_key: initial_key,
            last_tip: String::new(),
            taskbar_created_msg,
            lang: TrayLang::load(),
            tick_count: 0,
            last_write_alert_seq: 0,
            quitting: false,
            exit_reason: TrayExitReason::Quit,
        };
        add_tray_icon(hwnd, &mut state);
        TRAY_STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

        let _ = SetTimer(hwnd, TIMER_REFRESH_ID, 500, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Cleanup icon and capture exit reason
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().take() {
                exit_reason = st.exit_reason;
                let _ = DestroyIcon(st.current_icon);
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

    #[test]
    fn test_tray_icon_key_and_state_tag_variants() {
        let mut snap: crate::ipc::StatusSnapshot = serde_json::from_str(
            r#"{
                "pid": 1,
                "uptime_secs": 10,
                "sync_root": "E:\\Root",
                "cold_store": "F:\\Cold",
                "cold_store_health": "healthy",
                "last_cold_error": null,
                "max_cache_bytes": 0,
                "high_watermark_pct": 85,
                "low_watermark_pct": 70,
                "emergency_watermark_pct": 95,
                "estimated_cache_bytes": 0,
                "last_scan_ts_ms": 0,
                "fetch_requests": 0,
                "fetch_aligned": 0,
                "fetch_seq_coalesced": 0,
                "fetch_req_bytes": 0,
                "fetch_xfer_bytes": 0,
                "fetch_whole_files": 0,
                "fetch_whole_bytes": 0,
                "fetch_cancel_saved": 0,
                "fetch_errors": 0,
                "fetch_cancels": 0,
                "wb_completed": 0,
                "wb_errors": 0,
                "ren_propagated": 0,
                "del_propagated": 0,
                "dirty_pending": 0,
                "tbw_today_bytes": 0,
                "tbw_session_bytes": 0,
                "ghost_hits": 0,
                "rehydration_churn": 0,
                "reconcile_running": false,
                "evict_running": false,
                "last_reconcile": null,
                "last_evict": null
            }"#,
        )
        .unwrap();

        // Classic (no entry_path)
        assert_eq!(icon_key_for_snapshot(&snap).tier, TrayTierVisual::Classic);
        assert_eq!(format_entry_state_tag(&snap, TrayLang::Zh), "");

        // Auto Cold
        snap.entry_path = r"F:\Game".to_string();
        snap.entry_policy = "auto".to_string();
        snap.entry_mode = "cold".to_string();
        assert_eq!(icon_key_for_snapshot(&snap).tier, TrayTierVisual::AutoCold);
        assert_eq!(format_entry_state_tag(&snap, TrayLang::Zh), "[自动·冷盘]");
        assert_eq!(format_entry_state_tag(&snap, TrayLang::En), "[Auto·Cold]");

        // Auto Hot with active PIDs & cooldown
        snap.entry_mode = "hot".to_string();
        snap.entry_active_pids = 2;
        assert_eq!(icon_key_for_snapshot(&snap).tier, TrayTierVisual::AutoHot);
        assert_eq!(
            format_entry_state_tag(&snap, TrayLang::Zh),
            "[自动·热盘·2进程]"
        );
        snap.entry_active_pids = 0;
        snap.entry_cooldown_secs = Some(18);
        assert_eq!(
            format_entry_state_tag(&snap, TrayLang::Zh),
            "[自动·热盘·18s回冷]"
        );

        // Manual locks
        snap.entry_policy = "manual_hot".to_string();
        assert_eq!(icon_key_for_snapshot(&snap).tier, TrayTierVisual::LockedHot);
        assert_eq!(format_entry_state_tag(&snap, TrayLang::Zh), "[锁定热盘]");
        snap.entry_policy = "manual_cold".to_string();
        snap.entry_mode = "cold".to_string();
        assert_eq!(
            icon_key_for_snapshot(&snap).tier,
            TrayTierVisual::LockedCold
        );
        assert_eq!(format_entry_state_tag(&snap, TrayLang::Zh), "[锁定冷盘]");

        // Switching elevates health dot to Amber and shows live switching tag
        snap.entry_switching = "to_hot".to_string();
        assert_eq!(icon_key_for_snapshot(&snap).health, TrayHealthColor::Amber);
        assert_eq!(
            format_entry_state_tag(&snap, TrayLang::Zh),
            "[正在对齐切热盘...]"
        );
        snap.entry_switching.clear();
        snap.entry_dirty_blocked = true;
        assert_eq!(icon_key_for_snapshot(&snap).health, TrayHealthColor::Amber);
    }
}
