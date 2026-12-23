use anyhow::{Context, Result};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, ShellExecuteW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    KillTimer, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, TrackPopupMenu, TranslateMessage, HICON, ICONINFO, MF_DISABLED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

use crate::engine::{tray_color_for_snapshot, ReadyHandle, TrayHealthColor};
use crate::sync_root::to_wide;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const TIMER_REFRESH_ID: usize = 1;
const TRAY_ICON_ID: u32 = 1;

const IDM_STATUS: usize = 1001;
const IDM_OPEN_UI: usize = 1002;
const IDM_SYNC_NOW: usize = 1003;
const IDM_RECLAIM_NOW: usize = 1004;
const IDM_RELOAD_RULES: usize = 1005;
const IDM_OPEN_SYNC_ROOT: usize = 1006;
const IDM_OPEN_CONFIG: usize = 1007;
const IDM_OPEN_LOGS: usize = 1008;
const IDM_QUIT: usize = 1009;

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
    quitting: bool,
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
}

fn create_solid_dot_icon(r: u8, g: u8, b: u8) -> HICON {
    const SIZE: i32 = 16;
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
            let cx = (SIZE as f32 - 1.0) / 2.0;
            let cy = (SIZE as f32 - 1.0) / 2.0;
            for y in 0..SIZE {
                for x in 0..SIZE {
                    let dx = x as f32 - cx;
                    let dy = y as f32 - cy;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let px = if dist <= 5.8 {
                        // Outer white ring for dark/light taskbar contrast + colored core
                        let (cr, cg, cb) = if dist >= 4.4 { (245u8, 245u8, 245u8) } else { (r, g, b) };
                        (0xFFu32 << 24) | ((cr as u32) << 16) | ((cg as u32) << 8) | (cb as u32)
                    } else {
                        0u32
                    };
                    pixels[(y * SIZE + x) as usize] = px;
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

fn status_summary_line(st: &TrayState) -> String {
    let s = st.ready.status_provider.snapshot();
    let used_gb = s.estimated_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let max_gb = s.max_cache_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let tbw_gb = s.tbw_today_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let lim_gb = s.tbw_daily_limit_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if s.max_cache_bytes > 0 && s.tbw_daily_limit_bytes > 0 {
        format!(
            "TideCache: {:.2}/{:.1} GB · TBW {:.2}/{:.1} GB",
            used_gb, max_gb, tbw_gb, lim_gb
        )
    } else if s.max_cache_bytes > 0 {
        format!("TideCache: {:.2}/{:.1} GB · {}", used_gb, max_gb, s.cold_store_health)
    } else {
        format!("TideCache: {:.2} GB · {}", used_gb, s.cold_store_health)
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
    fill_tip(&mut nid.szTip, &status_summary_line(st));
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
    fill_tip(&mut nid.szTip, &status_summary_line(st));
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

pub fn launch_dashboard_ui(discovery_path: &Path) -> bool {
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

    let (summary, has_config, has_logs) = TRAY_STATE.with(|cell| {
        if let Some(ref st) = *cell.borrow() {
            (
                status_summary_line(st),
                st.config_path.is_some(),
                st.ready.log_dir.is_some(),
            )
        } else {
            ("TideCache".to_string(), false, false)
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
    add(IDM_OPEN_UI, "Open Dashboard", false);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_SYNC_NOW, "Sync Now", false);
    add(IDM_RECLAIM_NOW, "Reclaim Space", false);
    add(IDM_RELOAD_RULES, "Reload Rules", false);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_OPEN_SYNC_ROOT, "Open Sync Root", false);
    add(IDM_OPEN_CONFIG, "Open Config File", !has_config);
    add(IDM_OPEN_LOGS, "Open Log Folder", !has_logs);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add(IDM_QUIT, "Quit Safely", false);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = DestroyMenu(menu);
}

unsafe fn perform_graceful_shutdown(hwnd: HWND, is_os_endsession: bool) {
    let handle = TRAY_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if let Some(ref mut st) = *borrow {
            if st.quitting {
                return None;
            }
            st.quitting = true;
            st.shutdown_flag.store(true, Ordering::SeqCst);
            return st.engine_handle.take();
        }
        None
    });

    if let Some(h) = handle {
        if is_os_endsession {
            let reason = to_wide("TideCache is flushing cached writes safely to HDD...");
            let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR(reason.as_ptr()));
        }
        let _ = h.join();
        if is_os_endsession {
            let _ = ShutdownBlockReasonDestroy(hwnd);
        }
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
                IDM_QUIT => {
                    perform_graceful_shutdown(hwnd, false);
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_REFRESH_ID {
                TRAY_STATE.with(|cell| {
                    if let Some(ref mut st) = *cell.borrow_mut() {
                        update_tray_icon(hwnd, st);
                    }
                });
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            // Allow OS logoff/shutdown and handle actual drain inside WM_ENDSESSION.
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
) -> Result<()> {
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

        let icon_green = create_solid_dot_icon(22, 163, 74);
        let icon_amber = create_solid_dot_icon(245, 158, 11);
        let icon_red = create_solid_dot_icon(220, 38, 38);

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
            quitting: false,
        };
        add_tray_icon(hwnd, &state);
        TRAY_STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

        let _ = SetTimer(hwnd, TIMER_REFRESH_ID, 2000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Cleanup icons
        TRAY_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().take() {
                let _ = DestroyIcon(st.icon_green);
                let _ = DestroyIcon(st.icon_amber);
                let _ = DestroyIcon(st.icon_red);
            }
        });
    }
    Ok(())
}
