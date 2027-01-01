use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::TideConfig;
use crate::engine::{run_mount_engine, MountRuntimeArgs, ReadyHandle};
use crate::entry::{
    default_passthrough_state_file, get_junction_target, normalize_win_path, set_junction_target,
    PassthroughStateCache,
};
use crate::ipc::{send_ipc_post_json, send_ipc_request, InstanceDiscovery, StatusSnapshot};
use crate::placeholder::{get_compressed_file_size, is_placeholder_in_sync, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

/// Hidden helper invoked by scenario tests to create a real top-level Win32 window (triggering
/// `SetWinEventHook(EVENT_OBJECT_CREATE)`), hold it for `duration_ms`, and exit cleanly.
pub fn run_test_gui_window(duration_ms: u64) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE, SW_SHOWNOACTIVATE,
        WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use crate::sync_root::to_wide;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let cls = to_wide("TideCacheScenarioTestWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let title = to_wide("TideCache Scenario Test Window");
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            -2000,
            -2000,
            120,
            80,
            HWND::default(),
            None,
            hinst,
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let start = Instant::now();
        let mut msg = MSG::default();
        while start.elapsed() < Duration::from_millis(duration_ms) {
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

fn get_status(disc: &InstanceDiscovery) -> Result<StatusSnapshot> {
    let (code, body) = send_ipc_request(disc, "GET", "/api/status")?;
    if code != 200 {
        bail!("GET /api/status returned HTTP {}: {}", code, body);
    }
    Ok(serde_json::from_str(&body)?)
}

fn make_base_config(entry_dir: &Path, cold_dir: &Path, sync_dir: &Path) -> TideConfig {
    let mut cfg = TideConfig::default();
    cfg.mount.entry_path = Some(entry_dir.to_path_buf());
    cfg.mount.cold_store = Some(cold_dir.to_path_buf());
    cfg.mount.sync_root = Some(sync_dir.to_path_buf());
    cfg.writeback.enabled = true;
    cfg.writeback.debounce_ms = 200;
    cfg.reconcile.watch_cold_store = true;
    cfg.reconcile.interval_secs = 0;
    cfg.entry.default_mode = "cold".to_string();
    cfg.entry.auto_hot_on_launch = true;
    cfg.entry.auto_cold_delay_secs = 2;
    cfg.entry.passthrough_dirs = Vec::new();
    cfg
}

fn start_engine(
    cfg: TideConfig,
) -> Result<(
    Arc<AtomicBool>,
    ReadyHandle,
    InstanceDiscovery,
    thread::JoinHandle<Result<String>>,
)> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown);
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        run_mount_engine(MountRuntimeArgs {
            cfg,
            config_path: None,
            enable_file_logging: false,
            verbose: false,
            stop_file: None,
            reconcile_trigger: None,
            evict_trigger: None,
            external_shutdown: shutdown_bg,
            can_restart: false,
            on_ready: Some(Box::new(move |ready| {
                let _ = tx.send(ready);
            })),
        })
    });
    let ready = rx
        .recv_timeout(Duration::from_secs(15))
        .context("timed out waiting for mount engine to become ready")?;
    let disc = InstanceDiscovery {
        pid: std::process::id(),
        guid_short: crate::ipc::guid_short_for_sync_root(&ready.sync_root),
        entry_path: ready
            .entry_controller
            .as_ref()
            .map(|e| e.entry_path().to_path_buf()),
        sync_root: ready.sync_root.clone(),
        cold_store: ready.cold_store.clone(),
        port: ready.discovery_port,
        token: ready.discovery_token.clone(),
        started_at_ms: 0,
    };
    Ok((shutdown, ready, disc, handle))
}

fn stop_engine(shutdown: &AtomicBool, handle: thread::JoinHandle<Result<String>>) -> Result<()> {
    shutdown.store(true, Ordering::SeqCst);
    let res = handle
        .join()
        .map_err(|_| anyhow::anyhow!("engine thread panicked"))?;
    let _ = res?;
    Ok(())
}

fn switch_mode(disc: &InstanceDiscovery, policy: &str, force: bool) -> Result<(u16, String)> {
    let body = format!(r#"{{"policy":"{}","force":{}}}"#, policy, force);
    send_ipc_post_json(disc, "/api/actions/set-mode", &body)
}

fn usn_temp_state_file(sync_dir: &Path) -> std::path::PathBuf {
    let guid = crate::ipc::guid_short_for_sync_root(sync_dir);
    std::env::temp_dir()
        .join("TideCache")
        .join("state")
        .join(format!("usn_{}.state", guid))
}

fn prepare_fresh_sandbox(cold_dir: &Path, entry_dir: &Path, sync_dir: &Path) -> Result<()> {
    let _ = unregister_sync_root(sync_dir);
    let _ = fs::remove_dir(entry_dir);
    let _ = fs::remove_dir(sync_dir.join("OldLogs"));
    let _ = fs::remove_dir(sync_dir.join("DirtyLogs"));
    let _ = fs::remove_dir(sync_dir.join(r"AppA\Logs"));
    let _ = fs::remove_dir(sync_dir.join(r"AppA\Temp"));
    let _ = fs::remove_dir(sync_dir.join(r"NewGame\Logs"));
    let _ = fs::remove_file(usn_temp_state_file(sync_dir));
    let _ = fs::remove_file(default_passthrough_state_file(sync_dir));
    let _ = fs::remove_dir_all(sync_dir);
    let _ = fs::remove_dir_all(cold_dir);
    fs::create_dir_all(cold_dir)?;
    fs::create_dir_all(sync_dir)?;
    register_sync_root(sync_dir)?;
    Ok(())
}

fn cleanup_sandbox(hdd_sandbox: &Path, cold_dir: &Path, entry_dir: &Path, sync_dir: &Path) {
    let _ = fs::remove_dir(entry_dir);
    let _ = fs::remove_dir(sync_dir.join("OldLogs"));
    let _ = fs::remove_dir(sync_dir.join("DirtyLogs"));
    let _ = fs::remove_dir(sync_dir.join(r"AppA\Logs"));
    let _ = fs::remove_dir(sync_dir.join(r"AppA\Temp"));
    let _ = fs::remove_dir(sync_dir.join(r"NewGame\Logs"));
    let _ = fs::remove_file(usn_temp_state_file(sync_dir));
    let _ = fs::remove_file(default_passthrough_state_file(sync_dir));
    let _ = unregister_sync_root(sync_dir);
    let _ = fs::remove_dir_all(sync_dir);
    let _ = fs::remove_dir_all(cold_dir);
    let _ = fs::remove_dir(hdd_sandbox);
}

/// Gate 1: Phase 9 Locked-file writeback & zero-waste DeferredLocked probe (real CFAPI).
fn gate1_locked_writeback_deferred(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let init_data = pattern_bytes(32 * 1024, 0x11);
    fs::write(cold_dir.join("live_game.log"), &init_data)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let mut cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg.writeback.debounce_ms = 150;
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;

    let (code, body) = switch_mode(&disc, "manual_hot", false)?;
    if code != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("ManualHot failed: HTTP {} {}", code, body);
    }

    // 1a: Create a brand-new exclusive-locked log file (reproduces real game session logs
    //     opened with share_mode(0) and continuously appended to while running).
    //     FILE_ACTION_ADDED fires immediately -> writeback must hit DeferredLocked with 0 B HDD I/O.
    let session_log_path = sync_dir.join("live_session.log");
    let mut final_expected = Vec::new();
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(&session_log_path)
            .context("create live_session.log exclusively")?;

        for round in 0..4u8 {
            let chunk = pattern_bytes(4096, 0x20 + round);
            f.write_all(&chunk)?;
            f.flush()?;
            final_expected.extend_from_slice(&chunk);
            thread::sleep(Duration::from_millis(300));
        }

        // Wait until at least one DeferredLocked probe is recorded while handle is still open
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut snap = get_status(&disc)?;
        while Instant::now() < deadline && snap.wb_deferred_locked == 0 {
            thread::sleep(Duration::from_millis(100));
            snap = get_status(&disc)?;
        }

        if snap.wb_deferred_locked == 0 {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!(
                "expected wb_deferred_locked >= 1 while new log exclusively locked, got 0 (wb_completed={}, wb_errors={})",
                snap.wb_completed,
                snap.wb_errors
            );
        }
        if snap.wb_bytes_written != 0 {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!(
                "expected 0 wasted HDD write bytes while locked, got wb_bytes_written={}",
                snap.wb_bytes_written
            );
        }
        if snap.wb_errors != 0 || snap.cold_store_health != "healthy" {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!(
                "local sharing violation polluted health/errors: wb_errors={}, health={}",
                snap.wb_errors,
                snap.cold_store_health
            );
        }
        // Ensure no leftover .tidecache.tmp on cold_store
        let has_tmp = fs::read_dir(cold_dir)?
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tidecache.tmp"));
        if has_tmp {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!("unexpected .tidecache.tmp leftover on cold_store during locked defer");
        }
    } // Handle closed here; backoff retry should flush cleanly in one pass.

    let flush_deadline = Instant::now() + Duration::from_secs(6);
    let mut final_snap = get_status(&disc)?;
    while Instant::now() < flush_deadline
        && (final_snap.wb_completed == 0 || final_snap.dirty_pending > 0)
    {
        thread::sleep(Duration::from_millis(100));
        final_snap = get_status(&disc)?;
    }

    let cold_sha = sha256_file(&cold_dir.join("live_session.log"))?;
    let expected_sha = sha256_bytes(&final_expected);
    let in_sync = is_placeholder_in_sync(&session_log_path).unwrap_or(false);

    // 1b: Also verify existing hydrated placeholder exclusive append hits DeferredLocked while
    //     held open (0 wasted HDD bytes) and flushes byte-exact after close.
    let existing_log_path = sync_dir.join("live_game.log");
    let _ = fs::read(&existing_log_path)?;
    let pre_1b_snap = get_status(&disc)?;
    let deferred_before_1b = pre_1b_snap.wb_deferred_locked;
    let bytes_before_1b = pre_1b_snap.wb_bytes_written;
    let mut existing_expected = init_data.clone();
    {
        let mut f = OpenOptions::new()
            .write(true)
            .append(true)
            .share_mode(0)
            .open(&existing_log_path)
            .context("open existing live_game.log exclusively")?;
        for round in 0..2u8 {
            let extra = pattern_bytes(2048, 0x2E + round);
            f.write_all(&extra)?;
            f.flush()?;
            existing_expected.extend_from_slice(&extra);
            thread::sleep(Duration::from_millis(250));
        }
        let dl_1b_lock = Instant::now() + Duration::from_secs(3);
        let mut snap_1b_lock = get_status(&disc)?;
        while Instant::now() < dl_1b_lock && snap_1b_lock.wb_deferred_locked <= deferred_before_1b {
            thread::sleep(Duration::from_millis(100));
            snap_1b_lock = get_status(&disc)?;
        }
        if snap_1b_lock.wb_deferred_locked <= deferred_before_1b {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!(
                "1b expected wb_deferred_locked to increment while existing placeholder exclusively locked (before={}, now={})",
                deferred_before_1b,
                snap_1b_lock.wb_deferred_locked
            );
        }
        if snap_1b_lock.wb_bytes_written != bytes_before_1b {
            drop(f);
            let _ = stop_engine(&shutdown, handle);
            bail!(
                "1b expected 0 wasted HDD write bytes while locked (before={}, now={})",
                bytes_before_1b,
                snap_1b_lock.wb_bytes_written
            );
        }
    }
    let dl_exist = Instant::now() + Duration::from_secs(5);
    let mut post_1b_snap = get_status(&disc)?;
    while Instant::now() < dl_exist
        && (fs::metadata(cold_dir.join("live_game.log"))?.len() != existing_expected.len() as u64
            || post_1b_snap.dirty_pending > 0)
    {
        thread::sleep(Duration::from_millis(80));
        post_1b_snap = get_status(&disc)?;
    }
    let existing_sha_ok =
        sha256_file(&cold_dir.join("live_game.log"))? == sha256_bytes(&existing_expected);
    let existing_in_sync = is_placeholder_in_sync(&existing_log_path).unwrap_or(false);
    let sync_exist_len = fs::metadata(&existing_log_path).map(|m| m.len()).unwrap_or(0);
    let cold_exist_len = fs::metadata(cold_dir.join("live_game.log")).map(|m| m.len()).unwrap_or(0);
    stop_engine(&shutdown, handle)?;

    if cold_sha != expected_sha {
        bail!("cold_store live_session.log SHA-256 mismatch after unlock flush");
    }
    if !in_sync {
        bail!("live_session.log did not return to InSync after unlock flush");
    }
    if !existing_sha_ok || !existing_in_sync {
        bail!(
            "1b existing live_game.log post-close flush failed (sha_ok={}, in_sync={}, sync_len={}, cold_len={}, expected_len={})",
            existing_sha_ok,
            existing_in_sync,
            sync_exist_len,
            cold_exist_len,
            existing_expected.len()
        );
    }
    if post_1b_snap.wb_errors != 0 || post_1b_snap.cold_store_health != "healthy" {
        bail!(
            "post-1b unexpected errors/health: wb_errors={}, health={}",
            post_1b_snap.wb_errors,
            post_1b_snap.cold_store_health
        );
    }

    Ok(format!(
        "deferred_locked={}, wb_completed={}, wb_bytes_written={}, wb_errors=0, health=healthy",
        post_1b_snap.wb_deferred_locked, post_1b_snap.wb_completed, post_1b_snap.wb_bytes_written
    ))
}

/// Gate 2: ColdStoreWatcher + SelfWriteSuppressor anti-echo & sibling fidelity in Hot mode.
fn gate2_cold_watcher_self_write_suppressor(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let data_a_v1 = pattern_bytes(128 * 1024, 0x31);
    let data_b_v1 = pattern_bytes(64 * 1024, 0x32);
    fs::write(cold_dir.join("hot_a.bin"), &data_a_v1)?;
    fs::write(cold_dir.join("hot_b.bin"), &data_b_v1)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let mut cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg.writeback.debounce_ms = 200;
    cfg.reconcile.watch_cold_store = true;
    cfg.reconcile.interval_secs = 0;
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;

    let (code, body) = switch_mode(&disc, "manual_hot", false)?;
    if code != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("ManualHot failed: HTTP {} {}", code, body);
    }

    let sync_a = sync_dir.join("hot_a.bin");
    let sync_b = sync_dir.join("hot_b.bin");
    // Hydrate BOTH hot_a.bin AND hot_b.bin so hot_b genuinely holds v1 on SSD before external edit
    let _ = fs::read(&sync_a)?;
    let _ = fs::read(&sync_b)?;
    let phys_dl = Instant::now() + Duration::from_secs(2);
    let mut phys_b_before = get_compressed_file_size(&sync_b)?;
    while phys_b_before < 64 * 1024 && Instant::now() < phys_dl {
        thread::sleep(Duration::from_millis(50));
        phys_b_before = get_compressed_file_size(&sync_b)?;
    }
    if phys_b_before < 64 * 1024 || sha256_file(&sync_b)? != sha256_bytes(&data_b_v1) {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "Gate 2 precondition failed: hot_b.bin not hydrated with v1 on SSD (phys={} B)",
            phys_b_before
        );
    }

    // Modify hot_a.bin in Hot mode to trigger writeback -> HDD
    let data_a_v2 = pattern_bytes(128 * 1024, 0x41);
    fs::write(&sync_a, &data_a_v2)?;

    // Wait for writeback to complete
    let wb_deadline = Instant::now() + Duration::from_secs(4);
    let mut wb_done = false;
    while Instant::now() < wb_deadline {
        let s = get_status(&disc)?;
        if s.wb_completed >= 1 && s.dirty_pending == 0 {
            wb_done = true;
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }
    if !wb_done {
        let _ = stop_engine(&shutdown, handle);
        bail!("hot_a.bin writeback did not complete in time");
    }

    // Immediately inside the 3s SelfWriteSuppressor window, perform external HDD changes in the same directory:
    // 1) create a brand-new sibling file; 2) overwrite already-hydrated hot_b.bin (same 64 KiB size!) directly on cold_store.
    let ext_sibling_data = pattern_bytes(32 * 1024, 0x55);
    let data_b_v2 = pattern_bytes(64 * 1024, 0x56);
    fs::write(cold_dir.join("ext_sibling.bin"), &ext_sibling_data)?;
    fs::write(cold_dir.join("hot_b.bin"), &data_b_v2)?;

    // Wait for ColdStoreWatcher debounce (500ms) + processing: both ext_sibling creation AND hot_b invalidation (dehydration -> 0 B)
    let watch_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < watch_deadline
        && (!sync_dir.join("ext_sibling.bin").exists()
            || get_compressed_file_size(&sync_b).unwrap_or(1) > 0)
    {
        thread::sleep(Duration::from_millis(100));
    }
    // Give a brief settle window so any mistaken echo reconcile on hot_a would have already happened
    thread::sleep(Duration::from_millis(700));

    let phys_a_after = get_compressed_file_size(&sync_a)?;
    let phys_b_invalidated = get_compressed_file_size(&sync_b)?;
    let sibling_exists = sync_dir.join("ext_sibling.bin").exists();
    let sibling_sha_ok = if sibling_exists {
        sha256_file(&sync_dir.join("ext_sibling.bin"))? == sha256_bytes(&ext_sibling_data)
    } else {
        false
    };
    let b_sha_ok = sha256_file(&sync_b)? == sha256_bytes(&data_b_v2);
    let cold_a_ok = sha256_file(&cold_dir.join("hot_a.bin"))? == sha256_bytes(&data_a_v2);

    stop_engine(&shutdown, handle)?;

    if !cold_a_ok {
        bail!("hot_a.bin on cold_store did not match v2");
    }
    if phys_a_after < 64 * 1024 {
        bail!(
            "SelfWriteSuppressor echo failure: hot_a.bin was falsely dehydrated after writeback (phys={} B)",
            phys_a_after
        );
    }
    if !sibling_exists || !sibling_sha_ok {
        bail!(
            "ColdStoreWatcher missed external sibling file created within suppressor window (exists={}, sha_ok={})",
            sibling_exists,
            sibling_sha_ok
        );
    }
    if phys_b_invalidated != 0 || !b_sha_ok {
        bail!(
            "ColdStoreWatcher missed external update to hydrated hot_b.bin within suppressor window (phys_after_watch={} B, sha_ok={})",
            phys_b_invalidated,
            b_sha_ok
        );
    }

    Ok(format!(
        "hot_a retained {} B (0 echo); hydrated hot_b invalidated to 0 B & re-read v2; ext_sibling synced",
        phys_a_after
    ))
}

/// Gate 3: `passthrough_dirs` added to an already-populated existing directory in sync_root.
fn gate3_passthrough_existing_dir_migration(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    // Step 1: Run initially WITHOUT passthrough_dirs so sync_root\OldLogs and sync_root\DirtyLogs
    //         become real populated placeholder dirs.
    fs::create_dir_all(cold_dir.join("OldLogs"))?;
    fs::create_dir_all(cold_dir.join("DirtyLogs"))?;
    let old_log = pattern_bytes(16 * 1024, 0x61);
    let dirty_base = pattern_bytes(8 * 1024, 0x63);
    fs::write(cold_dir.join("OldLogs").join("preexisting.log"), &old_log)?;
    fs::write(cold_dir.join("DirtyLogs").join("base.log"), &dirty_base)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let cfg1 = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown1, _ready1, disc1, handle1) = start_engine(cfg1)?;
    let (c1, b1) = switch_mode(&disc1, "manual_hot", false)?;
    if c1 != 200 {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("initial ManualHot failed: HTTP {} {}", c1, b1);
    }
    // Hydrate the preexisting file inside sync_root\OldLogs
    let _ = fs::read(sync_dir.join("OldLogs").join("preexisting.log"))?;
    stop_engine(&shutdown1, handle1)?;

    // Step 2a: User adds clean "OldLogs" to passthrough_dirs and restarts -> must migrate with 0 dirty/wb
    let mut cfg2 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg2.entry.passthrough_dirs = vec!["OldLogs".to_string()];
    let (shutdown2, _ready2, disc2, handle2) = start_engine(cfg2)?;
    let (c2, b2) = switch_mode(&disc2, "manual_hot", false)?;
    if c2 != 200 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!("second ManualHot failed: HTTP {} {}", c2, b2);
    }

    let sync_oldlogs = sync_dir.join("OldLogs");
    let target = get_junction_target(&sync_oldlogs).ok().flatten();
    let expected_target = normalize_win_path(&cold_dir.join("OldLogs"));
    let is_passthrough_junction = target
        .as_deref()
        .map(|t| normalize_win_path(t) == expected_target)
        .unwrap_or(false);

    // 3a: Verify preexisting file still readable byte-exact, and new write bypasses directly to cold_store with 0 dirty/wb
    let preexisting_ok =
        sha256_file(&entry_dir.join("OldLogs").join("preexisting.log"))? == sha256_bytes(&old_log);
    let st_before_write = get_status(&disc2)?;
    let new_log = pattern_bytes(8192, 0x62);
    fs::write(entry_dir.join("OldLogs").join("after_passthrough.log"), &new_log)?;
    thread::sleep(Duration::from_millis(350));
    let st_after_write = get_status(&disc2)?;
    let direct_on_cold = cold_dir.join("OldLogs").join("after_passthrough.log").exists()
        && sha256_file(&cold_dir.join("OldLogs").join("after_passthrough.log"))?
            == sha256_bytes(&new_log);
    stop_engine(&shutdown2, handle2)?;

    if !is_passthrough_junction {
        bail!(
            "3a existing non-empty sync_root\\OldLogs was NOT converted to a passthrough junction (target={:?}, direct_on_cold={})",
            target,
            direct_on_cold
        );
    }
    if !preexisting_ok {
        bail!("3a preexisting.log SHA-256 mismatch after passthrough migration");
    }
    if !direct_on_cold {
        bail!("3a write through entry\\OldLogs did not bypass directly to cold_store");
    }
    if st_after_write.dirty_pending != 0
        || st_after_write.wb_completed != st_before_write.wb_completed
    {
        bail!(
            "3a passthrough write unexpectedly triggered writeback (dirty {}->{}, wb {}->{})",
            st_before_write.dirty_pending,
            st_after_write.dirty_pending,
            st_before_write.wb_completed,
            st_after_write.wb_completed
        );
    }

    // Step 2b: Plant an un-flushed (plain, non-placeholder -> NOT_IN_SYNC) file inside sync_root\DirtyLogs
    //          while engine is stopped, then restart with "DirtyLogs" in passthrough_dirs -> MUST refuse migration!
    let unsynced_data = pattern_bytes(4096, 0x64);
    fs::write(sync_dir.join("DirtyLogs").join("unsynced.log"), &unsynced_data)?;
    let mut cfg3 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg3.entry.passthrough_dirs = vec!["OldLogs".to_string(), "DirtyLogs".to_string()];
    cfg3.writeback.debounce_ms = 60_000;
    let (shutdown3, _ready3, _disc3, handle3) = start_engine(cfg3)?;
    let dirty_dir_target = get_junction_target(&sync_dir.join("DirtyLogs")).ok().flatten();
    let unsynced_preserved = sync_dir.join("DirtyLogs").join("unsynced.log").exists()
        && sha256_file(&sync_dir.join("DirtyLogs").join("unsynced.log"))?
            == sha256_bytes(&unsynced_data);
    stop_engine(&shutdown3, handle3)?;

    if dirty_dir_target.is_some() || !unsynced_preserved {
        bail!(
            "3b dirty-refusal guard failed on DirtyLogs (junction={:?}, unsynced_preserved={})",
            dirty_dir_target,
            unsynced_preserved
        );
    }

    // Step 3c: First boot with glob `**/Logs` (no pre-existing state cache):
    //          pre-Hot alignment barrier must discover AppA\Logs in one pass, create junction,
    //          bypass writes with 0 dirty/wb, and persist passthrough_<guid>.json.
    let state_file = default_passthrough_state_file(sync_dir);
    let _ = fs::remove_file(&state_file);
    fs::create_dir_all(cold_dir.join(r"AppA\Logs"))?;
    let boot_log = pattern_bytes(4096, 0x65);
    fs::write(cold_dir.join(r"AppA\Logs\boot.log"), &boot_log)?;

    let mut cfg4 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg4.entry.passthrough_dirs = vec!["**/Logs".to_string()];
    let (shutdown4, _ready4, disc4, handle4) = start_engine(cfg4)?;
    let (c4, b4) = switch_mode(&disc4, "manual_hot", false)?;
    if c4 != 200 {
        let _ = stop_engine(&shutdown4, handle4);
        bail!("3c ManualHot failed: HTTP {} {}", c4, b4);
    }
    let app_a_logs_target = get_junction_target(&sync_dir.join(r"AppA\Logs")).ok().flatten();
    let app_a_logs_ok = app_a_logs_target
        .as_deref()
        .map(|t| normalize_win_path(t) == normalize_win_path(&cold_dir.join(r"AppA\Logs")))
        .unwrap_or(false);
    let st4_before = get_status(&disc4)?;
    let glob_live = pattern_bytes(6144, 0x66);
    fs::write(entry_dir.join(r"AppA\Logs\glob_live.log"), &glob_live)?;
    thread::sleep(Duration::from_millis(350));
    let st4_after = get_status(&disc4)?;
    let glob_direct_on_cold = cold_dir.join(r"AppA\Logs\glob_live.log").exists()
        && sha256_file(&cold_dir.join(r"AppA\Logs\glob_live.log"))? == sha256_bytes(&glob_live);
    let cache_after_3c = PassthroughStateCache::load(&state_file);
    stop_engine(&shutdown4, handle4)?;

    if !app_a_logs_ok || !glob_direct_on_cold {
        bail!(
            "3c glob passthrough barrier failed (junction={:?}, direct_on_cold={})",
            app_a_logs_target,
            glob_direct_on_cold
        );
    }
    if st4_after.dirty_pending != 0 || st4_after.wb_completed != st4_before.wb_completed {
        bail!(
            "3c glob passthrough write triggered writeback (dirty {}->{}, wb {}->{})",
            st4_before.dirty_pending,
            st4_after.dirty_pending,
            st4_before.wb_completed,
            st4_after.wb_completed
        );
    }
    let cache_3c_has_appa = cache_after_3c
        .as_ref()
        .map(|c| {
            c.resolved_dirs
                .iter()
                .any(|d| d.eq_ignore_ascii_case(r"AppA\Logs"))
        })
        .unwrap_or(false);
    if !cache_3c_has_appa {
        bail!(
            "3c state cache missing AppA\\Logs after barrier reconcile: {:?}",
            cache_after_3c
        );
    }

    // Step 3d: Second boot hitting state cache -> O(1) startup restores removed junction
    //          immediately with passthrough_refresh_pending == false.
    let _ = fs::remove_dir(sync_dir.join(r"AppA\Logs"));
    let mut cfg5 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg5.entry.passthrough_dirs = vec!["**/Logs".to_string()];
    let (shutdown5, ready5, disc5, handle5) = start_engine(cfg5)?;
    let ec5 = ready5
        .entry_controller
        .clone()
        .context("3d missing entry_controller in ReadyHandle")?;
    let refresh_pending_3d = ec5.passthrough_refresh_pending();
    let app_a_restored_3d = get_junction_target(&sync_dir.join(r"AppA\Logs"))
        .ok()
        .flatten()
        .map(|t| normalize_win_path(&t) == normalize_win_path(&cold_dir.join(r"AppA\Logs")))
        .unwrap_or(false);
    let (c5, b5) = switch_mode(&disc5, "manual_hot", false)?;
    if c5 != 200 {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("3d ManualHot failed: HTTP {} {}", c5, b5);
    }
    if refresh_pending_3d || !app_a_restored_3d {
        let _ = stop_engine(&shutdown5, handle5);
        bail!(
            "3d O(1) cache-hit startup failed (refresh_pending={}, restored={})",
            refresh_pending_3d,
            app_a_restored_3d
        );
    }

    // Step 3e: Runtime incremental self-discovery — create NewGame\Logs directly in cold_store
    //          while running in Hot mode; passive ColdStoreWatcher must create junction & update cache.
    fs::create_dir_all(cold_dir.join(r"NewGame\Logs"))?;
    fs::write(cold_dir.join(r"NewGame\Logs\runtime.log"), b"rt-log")?;
    let deadline_3e = Instant::now() + Duration::from_secs(5);
    let mut newgame_ok = false;
    while Instant::now() < deadline_3e {
        let j_ok = get_junction_target(&sync_dir.join(r"NewGame\Logs"))
            .ok()
            .flatten()
            .map(|t| normalize_win_path(&t) == normalize_win_path(&cold_dir.join(r"NewGame\Logs")))
            .unwrap_or(false);
        let c_ok = PassthroughStateCache::load(&state_file)
            .map(|c| {
                c.resolved_dirs
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(r"NewGame\Logs"))
            })
            .unwrap_or(false);
        if j_ok && c_ok {
            newgame_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !newgame_ok {
        let _ = stop_engine(&shutdown5, handle5);
        bail!(
            "3e runtime ColdStoreWatcher failed to intercept NewGame\\Logs (junction={:?}, cache={:?})",
            get_junction_target(&sync_dir.join(r"NewGame\Logs")).ok().flatten(),
            PassthroughStateCache::load(&state_file)
        );
    }
    let st5_before = get_status(&disc5)?;
    let rt_write = pattern_bytes(4096, 0x67);
    fs::write(entry_dir.join(r"NewGame\Logs\live_write.log"), &rt_write)?;
    thread::sleep(Duration::from_millis(350));
    let st5_after = get_status(&disc5)?;
    let rt_direct = cold_dir.join(r"NewGame\Logs\live_write.log").exists()
        && sha256_file(&cold_dir.join(r"NewGame\Logs\live_write.log"))? == sha256_bytes(&rt_write);
    if !rt_direct || st5_after.dirty_pending != 0 || st5_after.wb_completed != st5_before.wb_completed
    {
        let _ = stop_engine(&shutdown5, handle5);
        bail!(
            "3e runtime NewGame\\Logs write failed passthrough check (direct={}, dirty {}->{}, wb {}->{})",
            rt_direct,
            st5_before.dirty_pending,
            st5_after.dirty_pending,
            st5_before.wb_completed,
            st5_after.wb_completed
        );
    }

    // Step 3f: Non-blocking hot-reload `update_config` adding `**/Temp` while running;
    //          EntryAutoWatcher background refresh must create AppA\Temp junction & update cache.
    fs::create_dir_all(cold_dir.join(r"AppA\Temp"))?;
    fs::write(cold_dir.join(r"AppA\Temp\temp.dat"), b"tmp-data")?;
    let mut updated_entry = ec5.config_snapshot();
    updated_entry.passthrough_dirs = vec!["**/Logs".to_string(), "**/Temp".to_string()];
    let t_reload = Instant::now();
    ec5.update_config(updated_entry);
    let reload_ms = t_reload.elapsed().as_millis();
    let deadline_3f = Instant::now() + Duration::from_secs(5);
    let mut temp_ok = false;
    while Instant::now() < deadline_3f {
        let j_ok = get_junction_target(&sync_dir.join(r"AppA\Temp"))
            .ok()
            .flatten()
            .map(|t| normalize_win_path(&t) == normalize_win_path(&cold_dir.join(r"AppA\Temp")))
            .unwrap_or(false);
        let c_ok = !ec5.passthrough_refresh_pending()
            && PassthroughStateCache::load(&state_file)
                .map(|c| {
                    c.resolved_dirs
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(r"AppA\Temp"))
                })
                .unwrap_or(false);
        if j_ok && c_ok {
            temp_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    stop_engine(&shutdown5, handle5)?;

    if !temp_ok {
        bail!(
            "3f hot-reload background refresh failed for AppA\\Temp (reload_ms={}, pending={}, junction={:?}, cache={:?})",
            reload_ms,
            ec5.passthrough_refresh_pending(),
            get_junction_target(&sync_dir.join(r"AppA\Temp")).ok().flatten(),
            PassthroughStateCache::load(&state_file)
        );
    }

    Ok(format!(
        "3a clean OldLogs migrated (0 dirty/wb); 3b DirtyLogs refused; 3c glob barrier+cache ok; 3d O(1) cache-hit startup ok; 3e runtime NewGame\\Logs intercepted; 3f hot-reload ({} ms) background refresh ok",
        reload_ms
    ))
}

/// Gate 4: Phase 11 Foolproofing completion — force=true override + ExternalDrift self-sync.
fn gate4_foolproofing_force_and_drift(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let current_exe = std::env::current_exe()?;
    fs::copy(&current_exe, cold_dir.join("fake_game.exe"))?;
    sync_placeholders(cold_dir, sync_dir)?;

    let cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;

    // 4a: Start real GUI window -> Auto-Hot -> non-forced ManualCold returns 409 -> force=true returns 200 Cold
    let mut game = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "3500"])
        .spawn()?;

    let hot_deadline = Instant::now() + Duration::from_secs(3);
    let mut in_hot = false;
    while Instant::now() < hot_deadline {
        let s = get_status(&disc)?;
        if s.entry_mode == "hot" && s.entry_active_pids >= 1 {
            in_hot = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    if !in_hot {
        let _ = game.kill();
        let _ = game.wait();
        let _ = stop_engine(&shutdown, handle);
        bail!("4a setup failed: fake_game.exe did not trigger Hot mode");
    }

    let (c_soft, b_soft) = switch_mode(&disc, "manual_cold", false)?;
    if c_soft != 409 {
        let _ = game.kill();
        let _ = game.wait();
        let _ = stop_engine(&shutdown, handle);
        bail!("4a expected 409 on non-forced ManualCold, got HTTP {} {}", c_soft, b_soft);
    }

    let (c_force, b_force) = switch_mode(&disc, "manual_cold", true)?;
    let st_force = get_status(&disc)?;
    let _ = game.wait();
    if c_force != 200 || st_force.entry_mode != "cold" || st_force.entry_policy != "manual_cold" {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "4a force=true override failed: HTTP {} {} (mode={}, policy={})",
            c_force,
            b_force,
            st_force.entry_mode,
            st_force.entry_policy
        );
    }

    // 4b: ExternalDrift — engine thinks it's Cold, external tool flips entry_dir -> sync_dir,
    //     then another ManualCold MUST detect real physical drift and repair entry_dir -> cold_dir.
    set_junction_target(entry_dir, sync_dir)?;
    let drifted = get_junction_target(entry_dir)?.unwrap_or_default();
    if normalize_win_path(&drifted) != normalize_win_path(sync_dir) {
        let _ = stop_engine(&shutdown, handle);
        bail!("4b failed to simulate external junction drift");
    }

    let (c_repair, b_repair) = switch_mode(&disc, "manual_cold", false)?;
    let repaired = get_junction_target(entry_dir)?.unwrap_or_default();
    stop_engine(&shutdown, handle)?;

    if c_repair != 200 {
        bail!("4b repair ManualCold returned HTTP {} {}", c_repair, b_repair);
    }
    if normalize_win_path(&repaired) != normalize_win_path(cold_dir) {
        bail!(
            "4b ExternalDrift NOT repaired: entry_dir still points to {:?} instead of {:?}",
            repaired,
            cold_dir
        );
    }

    Ok("4a force=true override 409->200 Cold OK; 4b ExternalDrift repaired to cold_store".to_string())
}

/// Gate 5: RamReadCache + cldflt.sys 327 Fault-Driven Self-Healing E2E Gate (B0 + S1/S2/S2b/S3 + Evict).
fn gate5_waf_and_ram_cache_gate(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let seq_len = 2 * 1024 * 1024;    // 2 MiB (512 x 4 KiB sequential reads)
    let sparse_len = 1024 * 1024;     // 1 MiB (4 x 4 KiB sparse reads spaced 256 KiB apart -> max 4 x 64 KiB NTFS sparse units)
    let wad_len = 2 * 1024 * 1024;    // 2 MiB simulated .wad.client archives
    let seq_data = pattern_bytes(seq_len, 0x71);
    let sparse_data = pattern_bytes(sparse_len, 0x72);
    let ctrl_data = pattern_bytes(wad_len, 0x73);
    let s1_data = pattern_bytes(wad_len, 0x74);
    let s2_data = pattern_bytes(wad_len, 0x75);
    let s2b_data = pattern_bytes(wad_len, 0x76);
    let s3_data = pattern_bytes(wad_len, 0x77);
    fs::write(cold_dir.join("wad_seq.bin"), &seq_data)?;
    fs::write(cold_dir.join("sparse_4k.bin"), &sparse_data)?;
    let game_data_dir = cold_dir.join("GameDemo").join("DATA");
    fs::create_dir_all(&game_data_dir)?;
    fs::write(game_data_dir.join("ctrl.wad.client"), &ctrl_data)?;
    fs::write(game_data_dir.join("s1.wad.client"), &s1_data)?;
    fs::write(game_data_dir.join("s2.wad.client"), &s2_data)?;
    fs::write(game_data_dir.join("s2b.wad.client"), &s2b_data)?;
    fs::write(game_data_dir.join("s3.wad.client"), &s3_data)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let (code, body) = switch_mode(&disc, "manual_hot", false)?;
    if code != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("ManualHot failed: HTTP {} {}", code, body);
    }

    // 5a: 4 KiB sequential stream (reproduces LoL .wad.client + Cache Manager ping-pong pattern)
    let mut seq_out = Vec::with_capacity(seq_len);
    {
        let mut f = File::open(sync_dir.join("wad_seq.bin"))?;
        let mut buf = [0u8; 4096];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            seq_out.extend_from_slice(&buf[..n]);
        }
    }
    if sha256_bytes(&seq_out) != sha256_bytes(&seq_data) {
        let _ = stop_engine(&shutdown, handle);
        bail!("5a wad_seq.bin SHA-256 mismatch");
    }

    // 5b: 4 x 4 KiB sparse random reads spaced 256 KiB apart (must not snowball)
    {
        let mut f = File::open(sync_dir.join("sparse_4k.bin"))?;
        let mut buf = [0u8; 4096];
        for i in 0..4usize {
            let off = i * 256 * 1024;
            f.seek(SeekFrom::Start(off as u64))?;
            f.read_exact(&mut buf)?;
            if buf[..] != sparse_data[off..off + 4096] {
                let _ = stop_engine(&shutdown, handle);
                bail!("5b sparse_4k.bin mismatch at offset {}", off);
            }
        }
    }

    // Allow any trailing Cache Manager probes to settle
    thread::sleep(Duration::from_millis(300));
    let snap_pre = get_status(&disc)?;
    let sparse_phys = get_compressed_file_size(&sync_dir.join("sparse_4k.bin"))?;

    if sparse_phys > 512 * 1024 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "5b sparse_4k.bin snowballed: phys={} B on 1 MiB file (only 16 KiB read)",
            sparse_phys
        );
    }
    if snap_pre.ram_cache_hits == 0 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "RamReadCache did not activate on 2 MiB 4K sequential stream (ram_cache_hits=0, requests={})",
            snap_pre.fetch_requests
        );
    }

    // 5c (B0 control): unpromoted PARTIAL file -> read 4 KiB at 0, then straddle at offset 4093 (mod4=1)
    let sync_game_data = sync_dir.join("GameDemo").join("DATA");
    let ctrl_path = sync_game_data.join("ctrl.wad.client");
    let b0_err327: bool = {
        let mut f = File::open(&ctrl_path)?;
        let mut first = [0u8; 4096];
        f.read_exact(&mut first)?;
        f.seek(SeekFrom::Start(4093))?;
        let mut straddle = [0u8; 8];
        match f.read_exact(&mut straddle) {
            Ok(()) => false,
            Err(e) => e.raw_os_error() == Some(327),
        }
    };

    // 5d: Inject simulated Event ID 1000 crash -> verify WholeOnly promotion + background completion of ctrl.wad.client
    let crash_payload = serde_json::json!({
        "action": "inject-crash",
        "event_id": 1000,
        "pid": std::process::id(),
        "app_path": entry_dir.join("GameDemo").join("Game.exe").display().to_string(),
        "exception_code": "0xc0000005"
    })
    .to_string();
    let (h_code, h_body) = crate::ipc::send_ipc_post_json(&disc, "/api/actions/fault-healing", &crash_payload)?;
    if h_code != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("5d inject-crash failed: HTTP {} {}", h_code, h_body);
    }
    let snap_promoted = get_status(&disc)?;
    if !snap_promoted
        .whole_only_rules
        .iter()
        .any(|r| r.game_root == "gamedemo" && r.ext == ".client")
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "5d WholeOnly rule (gamedemo, .client) not found in status: {:?}",
            snap_promoted.whole_only_rules
        );
    }
    // Wait for post-crash background completion to hydrate ctrl.wad.client to 100%
    let comp_dl = Instant::now() + Duration::from_secs(6);
    let mut ctrl_phys = get_compressed_file_size(&ctrl_path).unwrap_or(0);
    while ctrl_phys < wad_len as u64 && Instant::now() < comp_dl {
        thread::sleep(Duration::from_millis(80));
        ctrl_phys = get_compressed_file_size(&ctrl_path).unwrap_or(0);
    }
    if ctrl_phys < wad_len as u64 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "5d post-crash background completion did not hydrate ctrl.wad.client (phys={} < {})",
            ctrl_phys,
            wad_len
        );
    }

    // Helper to assert 100% residency (ranges == 1), SHA256 match, and zero 327 on mod4=1/2/3
    let verify_whole_file = |label: &str, p: &Path, expected: &[u8]| -> Result<()> {
        // Poll FSCTL_QUERY_ALLOCATED_RANGES briefly: cldflt.sys wakes the caller's ReadFile
        // concurrently with finalizing the last required chunk's NTFS sparse-allocation bitmap
        // (~sub-ms kernel epilogue).
        let dl = Instant::now() + Duration::from_secs(1);
        let mut ranges = crate::placeholder::query_allocated_ranges(p, expected.len() as u64)?;
        while (ranges.len() != 1 || ranges.iter().map(|(_, l)| *l).sum::<u64>() < expected.len() as u64)
            && Instant::now() < dl
        {
            thread::sleep(Duration::from_millis(20));
            ranges = crate::placeholder::query_allocated_ranges(p, expected.len() as u64)?;
        }
        let alloc_sum: u64 = ranges.iter().map(|(_, l)| *l).sum();
        if ranges.len() != 1 || alloc_sum < expected.len() as u64 {
            bail!(
                "{} not 100% resident: ranges={:?} (expected 1 range covering {} B)",
                label,
                ranges,
                expected.len()
            );
        }
        // Unaligned mod4 = 1, 2, 3 straddle reads must all succeed with zero 327
        let mut f = File::open(p)?;
        let mut probe = [0u8; 16];
        for off in [4093u64, 4094, 4095, 65533, 1_048_573] {
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(&mut probe)
                .with_context(|| format!("{} probe read at off={}", label, off))?;
            if probe[..] != expected[off as usize..off as usize + 16] {
                bail!("{} probe mismatch at offset {}", label, off);
            }
        }
        if sha256_file(p)? != sha256_bytes(expected) {
            bail!("{} SHA-256 mismatch vs cold store", label);
        }
        Ok(())
    };

    // 5e-S1: WholeOnly cold read starting at offset 0
    let s1_path = sync_game_data.join("s1.wad.client");
    {
        let mut f = File::open(&s1_path)?;
        let mut buf = [0u8; 4096];
        f.read_exact(&mut buf).context("5e-S1 initial read")?;
    }
    if let Err(e) = verify_whole_file("5e-S1", &s1_path, &s1_data) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e);
    }

    // 5e-S2: WholeOnly cold read starting at middle offset 1 MiB (prefix -> tail -> required LAST)
    let s2_path = sync_game_data.join("s2.wad.client");
    {
        let mut f = File::open(&s2_path)?;
        f.seek(SeekFrom::Start(1024 * 1024))?;
        let mut buf = [0u8; 4096];
        f.read_exact(&mut buf).context("5e-S2 initial read")?;
    }
    if let Err(e) = verify_whole_file("5e-S2", &s2_path, &s2_data) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e);
    }

    // 5e-S2b: WholeOnly first cold read at odd offset 4093
    let s2b_path = sync_game_data.join("s2b.wad.client");
    {
        let mut f = File::open(&s2b_path)?;
        f.seek(SeekFrom::Start(4093))?;
        let mut buf = [0u8; 8];
        f.read_exact(&mut buf).context("5e-S2b initial read")?;
    }
    if let Err(e) = verify_whole_file("5e-S2b", &s2b_path, &s2b_data) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e);
    }

    // 5e-S3: Dual-thread concurrent cold read on same WholeOnly file (TransferKey dedup)
    let s3_path = sync_game_data.join("s3.wad.client");
    {
        let p_a = s3_path.clone();
        let p_b = s3_path.clone();
        let ta = thread::spawn(move || -> Result<()> {
            let mut f = File::open(&p_a)?;
            let mut buf = [0u8; 8192];
            f.read_exact(&mut buf)?;
            Ok(())
        });
        let tb = thread::spawn(move || -> Result<()> {
            let mut f = File::open(&p_b)?;
            f.seek(SeekFrom::Start(1024 * 1024 + 1))?;
            let mut buf = [0u8; 8192];
            f.read_exact(&mut buf)?;
            Ok(())
        });
        if let Err(e) = ta.join().unwrap().and_then(|_| tb.join().unwrap()) {
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("5e-S3 concurrent cold read failed"));
        }
    }
    if let Err(e) = verify_whole_file("5e-S3", &s3_path, &s3_data) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e);
    }

    // 5f: Whole-file dehydrate s1.wad.client, verify 0 B resident (no partial holes), then re-read at odd offset
    crate::placeholder::safe_dehydrate_placeholder(&s1_path, 0, -1, None, None)?;
    let s1_after_dehyd = get_compressed_file_size(&s1_path)?;
    if s1_after_dehyd != 0 {
        let _ = stop_engine(&shutdown, handle);
        bail!("5f s1.wad.client did not dehydrate cleanly to 0 B (phys={})", s1_after_dehyd);
    }
    {
        let mut f = File::open(&s1_path)?;
        f.seek(SeekFrom::Start(4093))?;
        let mut buf = [0u8; 16];
        f.read_exact(&mut buf).context("5f rehydrate initial read")?;
    }
    if let Err(e) = verify_whole_file("5f-Rehydrate", &s1_path, &s1_data) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e);
    }

    let snap = get_status(&disc)?;
    stop_engine(&shutdown, handle)?;

    if snap.fetch_errors != 0 {
        bail!("fetch_errors={} (expected 0)", snap.fetch_errors);
    }
    if snap.fetch_whole_files < 4 {
        bail!(
            "expected fetch_whole_files >= 4, got {}",
            snap.fetch_whole_files
        );
    }

    Ok(format!(
        "ram_hits={}, sparse_phys={} B, B0_327={}, WholeOnly S1/S2/S2b/S3+Evict PASS (whole_files={}, errors=0)",
        snap.ram_cache_hits, sparse_phys, b0_err327, snap.fetch_whole_files
    ))
}

/// Gate 6: File truncate (128 KiB -> 4 KiB -> 0 B in Hot, and Cold-side truncate -> Hot align).
fn gate6_truncate_and_zero_byte_lifecycle(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let full_hot = pattern_bytes(128 * 1024, 0x81);
    let full_cold = pattern_bytes(128 * 1024, 0x82);
    fs::write(cold_dir.join("trunc_hot.bin"), &full_hot)?;
    fs::write(cold_dir.join("trunc_cold.bin"), &full_cold)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let mut cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg.writeback.debounce_ms = 150;
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let (code, body) = switch_mode(&disc, "manual_hot", false)?;
    if code != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("ManualHot failed: HTTP {} {}", code, body);
    }

    // 6a: Hydrate trunc_hot.bin, truncate to 4096 B, wait for writeback, then truncate to 0 B
    let sync_hot = sync_dir.join("trunc_hot.bin");
    let _ = fs::read(&sync_hot)?;
    {
        let f = OpenOptions::new().write(true).open(&sync_hot)?;
        f.set_len(4096)?;
    }
    let dl1 = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl1
        && fs::metadata(cold_dir.join("trunc_hot.bin"))?.len() != 4096
    {
        thread::sleep(Duration::from_millis(80));
    }
    if fs::metadata(cold_dir.join("trunc_hot.bin"))?.len() != 4096
        || sha256_file(&cold_dir.join("trunc_hot.bin"))? != sha256_bytes(&full_hot[..4096])
    {
        let _ = stop_engine(&shutdown, handle);
        bail!("6a Hot->Cold truncate to 4096 B failed or SHA mismatch");
    }

    {
        let f = OpenOptions::new().write(true).open(&sync_hot)?;
        f.set_len(0)?;
    }
    let dl2 = Instant::now() + Duration::from_secs(4);
    while Instant::now() < dl2
        && (fs::metadata(cold_dir.join("trunc_hot.bin"))?.len() != 0
            || get_status(&disc)?.dirty_pending > 0)
    {
        thread::sleep(Duration::from_millis(80));
    }
    let hot_zero_in_sync = is_placeholder_in_sync(&sync_hot).unwrap_or(false);
    let hot_zero_read = fs::read(&sync_hot)?;
    if fs::metadata(cold_dir.join("trunc_hot.bin"))?.len() != 0
        || !hot_zero_in_sync
        || !hot_zero_read.is_empty()
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "6a Hot->Cold truncate to 0 B failed (cold_len={}, in_sync={}, read_len={})",
            fs::metadata(cold_dir.join("trunc_hot.bin"))?.len(),
            hot_zero_in_sync,
            hot_zero_read.len()
        );
    }

    // 6b: Hydrate trunc_cold.bin on SSD FIRST (128 KiB), then switch Cold, truncate on cold_store
    //     from 128 KiB -> 4096 B, switch Hot, and verify hydrated placeholder shrinks cleanly to 4096 B.
    let sync_cold = sync_dir.join("trunc_cold.bin");
    let _ = fs::read(&sync_cold)?;
    let phys_cold_pre = get_compressed_file_size(&sync_cold)?;
    if phys_cold_pre < 128 * 1024 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "6b precondition failed: trunc_cold.bin not hydrated before Cold truncate (phys={} B)",
            phys_cold_pre
        );
    }

    let (c_cold, b_cold) = switch_mode(&disc, "manual_cold", false)?;
    if c_cold != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("6b ManualCold failed: HTTP {} {}", c_cold, b_cold);
    }
    {
        let f = OpenOptions::new()
            .write(true)
            .open(cold_dir.join("trunc_cold.bin"))?;
        f.set_len(4096)?;
    }
    let (c_hot2, b_hot2) = switch_mode(&disc, "manual_hot", false)?;
    if c_hot2 != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("6b second ManualHot failed: HTTP {} {}", c_hot2, b_hot2);
    }
    let sync_cold_len = fs::metadata(&sync_cold)?.len();
    let read_res = fs::read(&sync_cold);
    stop_engine(&shutdown, handle)?;
    let read_back = read_res?;

    if sync_cold_len != 4096
        || read_back.len() != 4096
        || sha256_bytes(&read_back) != sha256_bytes(&full_cold[..4096])
    {
        bail!(
            "6b Cold->Hot hydrated truncated file mismatch (meta_len={}, read_len={}, expected 4096)",
            sync_cold_len,
            read_back.len()
        );
    }

    Ok("6a Hot truncate 128K->4K->0B InSync; 6b hydrated Cold truncate 128K->4K aligned cleanly".to_string())
}

/// Gate 7: Cold-mode incremental watcher sync, offline reconcile, and orphaned `.tidecache.tmp` isolation.
fn gate7_cold_incremental_sync_and_orphan_tmp(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let base_data = pattern_bytes(32 * 1024, 0x91);
    let tmp_garbage = pattern_bytes(16 * 1024, 0xEE);
    fs::write(cold_dir.join("sync_base.bin"), &base_data)?;
    // Simulate a crash-leftover .tidecache.tmp on cold_store
    fs::write(cold_dir.join(".sync_base.bin.tidecache.tmp"), &tmp_garbage)?;
    sync_placeholders(cold_dir, sync_dir)?;

    // Run 1: First Cold -> Hot isolates orphan .tidecache.tmp
    let cfg1 = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown1, _ready1, disc1, handle1) = start_engine(cfg1)?;

    let (c1, b1) = switch_mode(&disc1, "manual_hot", false)?;
    if c1 != 200 {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7 first ManualHot failed: HTTP {} {}", c1, b1);
    }
    if sync_dir.join(".sync_base.bin.tidecache.tmp").exists() {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7b orphan .tidecache.tmp leaked into sync_root as a placeholder!");
    }
    let read_base = fs::read(sync_dir.join("sync_base.bin"))?;
    if sha256_bytes(&read_base) != sha256_bytes(&base_data) {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7b sync_base.bin corrupted by orphan .tidecache.tmp");
    }

    // Flip Cold -> modify & add on cold_store -> Hot (Cold-mode ReadDirectoryChangesW incremental path queue!)
    let (c4, b4) = switch_mode(&disc1, "manual_cold", false)?;
    if c4 != 200 {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7 ManualCold failed: HTTP {} {}", c4, b4);
    }
    let updated_data = pattern_bytes(48 * 1024, 0x92);
    let added_data = pattern_bytes(24 * 1024, 0x93);
    fs::write(cold_dir.join("sync_base.bin"), &updated_data)?;
    fs::write(cold_dir.join("sync_added.bin"), &added_data)?;
    // Brief wait so ColdStoreWatcher delivers the ReadDirectoryChangesW events before Cold -> Hot
    thread::sleep(Duration::from_millis(250));

    let (c5, b5) = switch_mode(&disc1, "manual_hot", false)?;
    if c5 != 200 {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7 ManualHot (after Cold edits under watcher) failed: HTTP {} {}", c5, b5);
    }
    let st3 = get_status(&disc1)?;
    let read_upd = fs::read(sync_dir.join("sync_base.bin"))?;
    let read_add = fs::read(sync_dir.join("sync_added.bin"))?;
    stop_engine(&shutdown1, handle1)?;

    if st3.last_reconcile.is_none() || st3.entry_cold_incremental_count == 0 {
        bail!(
            "7a Cold-mode incremental path queue did not run (cold_incr={}, last_reconcile={:?})",
            st3.entry_cold_incremental_count,
            st3.last_reconcile
        );
    }
    if sha256_bytes(&read_upd) != sha256_bytes(&updated_data) {
        bail!("7a Cold-mode incremental sync missed updated sync_base.bin");
    }
    if sha256_bytes(&read_add) != sha256_bytes(&added_data) {
        bail!("7a Cold-mode incremental sync missed newly added sync_added.bin");
    }

    // Run 2: Offline modifications while TideCache is CLOSED (update + add + delete) ->
    //        Restart MUST reconcile all changes before entering Hot.
    let offline_v3 = pattern_bytes(40 * 1024, 0x94);
    let offline_new = pattern_bytes(20 * 1024, 0x95);
    fs::write(cold_dir.join("sync_base.bin"), &offline_v3)?;
    fs::write(cold_dir.join("sync_offline.bin"), &offline_new)?;
    fs::remove_file(cold_dir.join("sync_added.bin"))?;

    let cfg2 = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown2, _ready2, disc2, handle2) = start_engine(cfg2)?;
    let (c6, b6) = switch_mode(&disc2, "manual_hot", false)?;
    if c6 != 200 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!("7 Run 2 ManualHot (offline reconcile) failed: HTTP {} {}", c6, b6);
    }
    let read_v3 = fs::read(sync_dir.join("sync_base.bin"))?;
    let read_off = fs::read(sync_dir.join("sync_offline.bin"))?;
    let deleted_gone = !sync_dir.join("sync_added.bin").exists();
    stop_engine(&shutdown2, handle2)?;

    if sha256_bytes(&read_v3) != sha256_bytes(&offline_v3) {
        bail!("7a offline reconcile missed updated sync_base.bin");
    }
    if sha256_bytes(&read_off) != sha256_bytes(&offline_new) {
        bail!("7a offline reconcile missed newly added sync_offline.bin");
    }
    if !deleted_gone {
        bail!("7a offline reconcile missed deleted sync_added.bin");
    }

    Ok(format!(
        "7a cold_incr={} & offline reconcile verified; 7b orphan .tidecache.tmp isolated",
        st3.entry_cold_incremental_count
    ))
}

/// Gate 8: Real small-VHDX `disk_guard` low-space emergency breaking through
/// `max_cache_mb` and `min_residency_secs`, while strictly protecting dirty files.
fn gate8_vhdx_disk_guard_protects_dirty(
    cold_dir: &Path,
    entry_dir: &Path,
    vhdx_sync_dir: &Path,
) -> Result<String> {
    let vhdx_root = vhdx_sync_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("vhdx_sync_root must be a subdirectory on the VHDX volume"))?;
    let balloon_path = vhdx_root.join("tidecache_balloon.bin");
    let _ = fs::remove_file(&balloon_path);

    prepare_fresh_sandbox(cold_dir, entry_dir, vhdx_sync_dir)?;

    let (free_init, total_init) = crate::eviction::query_volume_space(vhdx_sync_dir)
        .ok_or_else(|| anyhow::anyhow!("query_volume_space failed on {}", vhdx_sync_dir.display()))?;
    if total_init > 512 * 1024 * 1024 {
        bail!(
            "refusing to run Gate 8 balloon fill on large volume ({} MiB); mount a <= 512 MiB VHDX",
            total_init / (1024 * 1024)
        );
    }

    // Use 2 x 2 MiB files (4 MiB total -> disk_guard target low_bytes = 2 MiB).
    // Hydrate `dirty_edit.bin` FIRST (oldest last_access!) and `normal_a.bin` LAST:
    // eviction MUST explicitly skip `dirty_edit.bin` and reclaim `normal_a.bin`.
    let sz = 2 * 1024 * 1024usize;
    let data_dirty = pattern_bytes(sz, 0xA4);
    let data_a = pattern_bytes(sz, 0xA1);
    fs::write(cold_dir.join("dirty_edit.bin"), &data_dirty)?;
    fs::write(cold_dir.join("normal_a.bin"), &data_a)?;
    sync_placeholders(cold_dir, vhdx_sync_dir)?;

    let mut cfg = make_base_config(entry_dir, cold_dir, vhdx_sync_dir);
    cfg.cache.max_cache_mb = 500; // Way above 4 MiB so normal watermark NEVER triggers
    cfg.cache.high_watermark = 85;
    cfg.cache.low_watermark = 50;
    cfg.cache.min_residency_secs = 3600; // 1h residency lock
    cfg.writeback.debounce_ms = 60_000; // Keep dirty_edit.bin dirty during eviction check

    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let (c_hot, b_hot) = switch_mode(&disc, "manual_hot", false)?;
    if c_hot != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("ManualHot failed: HTTP {} {}", c_hot, b_hot);
    }

    // Hydrate dirty FIRST (oldest last_access), normal_a LAST
    let _ = fs::read(vhdx_sync_dir.join("dirty_edit.bin"))?;
    thread::sleep(Duration::from_millis(30));
    let _ = fs::read(vhdx_sync_dir.join("normal_a.bin"))?;

    // Mutate dirty_edit.bin so it becomes NOT_IN_SYNC dirty
    {
        let mut f = OpenOptions::new()
            .write(true)
            .open(vhdx_sync_dir.join("dirty_edit.bin"))?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&pattern_bytes(4096, 0xDF))?;
        f.flush()?;
    }
    thread::sleep(Duration::from_millis(250));

    let st_pre = get_status(&disc)?;
    let dirty_is_unsync = !is_placeholder_in_sync(&vhdx_sync_dir.join("dirty_edit.bin")).unwrap_or(true);
    if st_pre.dirty_pending == 0 && !dirty_is_unsync {
        let _ = stop_engine(&shutdown, handle);
        bail!("Gate 8 precondition failed: dirty_edit.bin is neither dirty_pending nor NOT_IN_SYNC");
    }

    // Step 1: With plenty of free space (> 5%), trigger evict -> MUST evict 0 files
    let (ce1, be1) = send_ipc_request(&disc, "POST", "/api/actions/evict")?;
    if ce1 != 200 && ce1 != 202 {
        let _ = stop_engine(&shutdown, handle);
        bail!("first evict returned HTTP {} {}", ce1, be1);
    }
    thread::sleep(Duration::from_millis(600));
    let phys_a_before = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    if phys_a_before < sz as u64 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "premature eviction while VHDX had plenty of free space (free={} MiB, a={})",
            free_init / (1024 * 1024),
            phys_a_before
        );
    }

    // Step 2: Fill balloon.bin on VHDX until free < 5% (real disk_guard critical condition)
    let (free_now, total_now) = crate::eviction::query_volume_space(vhdx_sync_dir).unwrap();
    let target_free = (total_now / 25).max(512 * 1024); // ~4% free (< 5% threshold)
    let fill_bytes = free_now.saturating_sub(target_free);
    {
        let mut bf = File::create(&balloon_path)?;
        let chunk = vec![0x5Au8; 512 * 1024];
        let mut rem = fill_bytes;
        while rem > 0 {
            let n = rem.min(chunk.len() as u64) as usize;
            bf.write_all(&chunk[..n])?;
            rem -= n as u64;
        }
        bf.sync_all()?;
    }
    let crit = crate::eviction::is_volume_critically_low(vhdx_sync_dir);
    if !crit {
        let _ = fs::remove_file(&balloon_path);
        let _ = stop_engine(&shutdown, handle);
        bail!("balloon fill did not reach is_volume_critically_low == true");
    }

    // Step 3: Trigger evict -> disk_guard MUST break through max_cache_mb + min_residency
    let (ce2, be2) = send_ipc_request(&disc, "POST", "/api/actions/evict")?;
    if ce2 != 200 && ce2 != 202 {
        let _ = fs::remove_file(&balloon_path);
        let _ = stop_engine(&shutdown, handle);
        bail!("emergency evict returned HTTP {} {}", ce2, be2);
    }
    let dl = Instant::now() + Duration::from_secs(5);
    let mut phys_a_after = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    while Instant::now() < dl && phys_a_after > 0 {
        thread::sleep(Duration::from_millis(100));
        phys_a_after = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    }
    let phys_dirty_after = get_compressed_file_size(&vhdx_sync_dir.join("dirty_edit.bin"))?;

    // Release balloon space and verify evicted normal file re-hydrates byte-exact
    let _ = fs::remove_file(&balloon_path);
    let rehyd_ok = if phys_a_after == 0 {
        sha256_file(&vhdx_sync_dir.join("normal_a.bin"))? == sha256_bytes(&data_a)
    } else {
        false
    };

    stop_engine(&shutdown, handle)?;
    let _ = unregister_sync_root(vhdx_sync_dir);
    let _ = fs::remove_dir_all(vhdx_sync_dir);

    if phys_a_after > 0 {
        bail!(
            "disk_guard failed to reclaim clean file under <5% free space (normal_a={})",
            phys_a_after
        );
    }
    if phys_dirty_after < sz as u64 {
        bail!("disk_guard violated dirty immunity (dirty_edit.bin phys={})", phys_dirty_after);
    }
    if !rehyd_ok {
        bail!("evicted normal file failed byte-exact re-hydration after balloon cleanup");
    }

    Ok(format!(
        "VHDX {} MiB <5% disk_guard reclaimed normal_a=0 B; oldest dirty={} B actively protected; re-hydration SHA OK",
        total_now / (1024 * 1024),
        phys_dirty_after
    ))
}

/// Gate 9: Combined crash disaster — hard-kill (`TerminateProcess`) in Hot mode with un-flushed
/// dirty file + leftover `.tidecache.tmp`, then verify startup self-healing & dirty rescue.
fn gate9_hard_kill_hot_dirty_and_tmp_recovery(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let survivor_data = pattern_bytes(64 * 1024, 0xC1);
    let existing_v1 = pattern_bytes(32 * 1024, 0xC3);
    fs::write(cold_dir.join("survivor.bin"), &survivor_data)?;
    fs::write(cold_dir.join("existing_dirty.bin"), &existing_v1)?;
    sync_placeholders(cold_dir, sync_dir)?;

    let sandbox_parent = cold_dir.parent().unwrap_or(cold_dir);
    let cfg_path = sandbox_parent.join("gate9_crash.toml");
    let cfg_toml = format!(
        r#"[mount]
entry_path = '{entry}'
cold_store = '{cold}'
sync_root = '{sync}'

[entry]
default_mode = "hot"
auto_hot_on_launch = false

[writeback]
enabled = true
debounce_ms = 60000

[reconcile]
interval_secs = 0
watch_cold_store = false

[logging]
enable_file_logging = false
"#,
        entry = entry_dir.display(),
        cold = cold_dir.display(),
        sync = sync_dir.display(),
    );
    fs::write(&cfg_path, cfg_toml)?;

    // Spawn real child process in Hot mode with 60s writeback debounce
    let exe = std::env::current_exe()?;
    let mut child = std::process::Command::new(&exe)
        .args(["mount", "--config", &cfg_path.to_string_lossy()])
        .spawn()
        .context("spawn child tidecache-cli mount for Gate 9")?;

    // Wait until entry_dir points to sync_dir (Hot mode active)
    let ready_dl = Instant::now() + Duration::from_secs(10);
    let mut is_hot = false;
    while Instant::now() < ready_dl {
        if let Ok(Some(t)) = get_junction_target(entry_dir) {
            if normalize_win_path(&t) == normalize_win_path(sync_dir) {
                is_hot = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    if !is_hot {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&cfg_path);
        bail!("Gate 9 child mount did not enter Hot mode in time");
    }

    // Hydrate survivor.bin & existing_dirty.bin, write BOTH a new un-flushed dirty file AND an
    // in-place edit to existing_dirty.bin, and plant orphan .tidecache.tmp on cold_store.
    let _ = fs::read(entry_dir.join("survivor.bin"))?;
    let _ = fs::read(entry_dir.join("existing_dirty.bin"))?;
    let dirty_payload = pattern_bytes(32 * 1024, 0xC2);
    let mut existing_v2 = existing_v1.clone();
    let patch_head = pattern_bytes(4096, 0xC4);
    existing_v2[..4096].copy_from_slice(&patch_head);
    fs::write(entry_dir.join("crash_dirty.sav"), &dirty_payload)?;
    {
        let mut f = OpenOptions::new()
            .write(true)
            .open(entry_dir.join("existing_dirty.bin"))?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&patch_head)?;
        f.flush()?;
    }
    fs::write(cold_dir.join(".survivor.bin.tidecache.tmp"), &pattern_bytes(8192, 0xEE))?;
    thread::sleep(Duration::from_millis(200));

    // Confirm neither dirty file has flushed yet (debounce is 60s), then hard-kill child!
    if cold_dir.join("crash_dirty.sav").exists()
        || sha256_file(&cold_dir.join("existing_dirty.bin"))? != sha256_bytes(&existing_v1)
    {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(&cfg_path);
        bail!("Gate 9 precondition failed: dirty file flushed before kill");
    }
    child.kill().context("TerminateProcess on child mount")?;
    let _ = child.wait();
    let _ = fs::remove_file(&cfg_path);

    // Verify stale Hot junction persists after hard-kill
    let stale_target = get_junction_target(entry_dir)?.unwrap_or_default();
    if normalize_win_path(&stale_target) != normalize_win_path(sync_dir) {
        bail!("expected stale Hot junction after hard-kill, got {:?}", stale_target);
    }

    // Restart engine in default_mode = "cold" -> must rescue BOTH dirty files & self-heal to Cold!
    let mut cfg_rec = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg_rec.entry.default_mode = "cold".to_string();
    cfg_rec.writeback.debounce_ms = 200;
    let (shutdown, _ready, disc, handle) = start_engine(cfg_rec)?;

    let st = get_status(&disc)?;
    let healed_target = get_junction_target(entry_dir)?.unwrap_or_default();
    let rescued_exists = cold_dir.join("crash_dirty.sav").exists();
    let rescued_sha_ok = if rescued_exists {
        sha256_file(&cold_dir.join("crash_dirty.sav"))? == sha256_bytes(&dirty_payload)
    } else {
        false
    };
    let existing_rescued_ok =
        sha256_file(&cold_dir.join("existing_dirty.bin"))? == sha256_bytes(&existing_v2);

    // Now flip Cold -> Hot so pre-Hot alignment reconcile ACTUALLY scans cold_dir containing
    // `.survivor.bin.tidecache.tmp`, proving orphan .tmp is truly filtered during reconcile!
    let (c_hot_after, b_hot_after) = switch_mode(&disc, "manual_hot", false)?;
    let st_hot = get_status(&disc)?;
    let tmp_leaked = sync_dir.join(".survivor.bin.tidecache.tmp").exists();
    let survivor_ok = sha256_file(&cold_dir.join("survivor.bin"))? == sha256_bytes(&survivor_data);
    stop_engine(&shutdown, handle)?;

    if st.entry_mode != "cold" || normalize_win_path(&healed_target) != normalize_win_path(cold_dir) {
        bail!(
            "stale Hot junction did not self-heal to Cold after crash (mode={}, target={:?})",
            st.entry_mode,
            healed_target
        );
    }
    if !rescued_exists || !rescued_sha_ok {
        bail!(
            "un-flushed crash_dirty.sav was NOT rescued to cold_store (exists={}, sha_ok={})",
            rescued_exists,
            rescued_sha_ok
        );
    }
    if !existing_rescued_ok {
        bail!("un-flushed in-place edit on existing_dirty.bin was NOT rescued to cold_store");
    }
    if c_hot_after != 200 || st_hot.last_reconcile.is_none() {
        bail!(
            "post-recovery Cold->Hot reconcile did not run (HTTP {} {}, last_reconcile={:?})",
            c_hot_after,
            b_hot_after,
            st_hot.last_reconcile
        );
    }
    if tmp_leaked || !survivor_ok {
        bail!(
            "orphan .tidecache.tmp leaked or corrupted survivor (leaked={}, survivor_ok={})",
            tmp_leaked,
            survivor_ok
        );
    }

    Ok("hard-kill in Hot mode: new + existing dirty rescued SHA-256 exact, Hot->Cold self-healed, post-reconcile .tmp isolated".to_string())
}

/// Gate 10: Consolidated Phase 11 core checks — 4-thread concurrent reads across 20 atomic
/// Cold<->Hot flips, dirty-drain 409->200 gate, and ManualCold/Auto/ManualHot policy arbitration.
fn gate10_concurrent_flips_dirty_drain_and_policy_arbitration(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let shared_data = pattern_bytes(128 * 1024, 0x71);
    let shared_sha = sha256_bytes(&shared_data);
    fs::write(cold_dir.join("shared.bin"), &shared_data)?;
    let drain_init = pattern_bytes(32 * 1024, 0x72);
    fs::write(cold_dir.join("drain_test.bin"), &drain_init)?;
    let current_exe = std::env::current_exe()?;
    fs::copy(&current_exe, cold_dir.join("fake_game.exe"))?;
    sync_placeholders(cold_dir, sync_dir)?;

    let cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;

    // 10a: 4-thread concurrent reads across 20 atomic Cold <-> Hot flips (0 errors)
    let stop_readers = Arc::new(AtomicBool::new(false));
    let read_errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read_ok = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&stop_readers);
        let errs = Arc::clone(&read_errors);
        let oks = Arc::clone(&read_ok);
        let p = entry_dir.join("shared.bin");
        workers.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match fs::read(&p) {
                    Ok(buf) if sha256_bytes(&buf) == shared_sha => {
                        oks.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        errs.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        }));
    }

    for i in 0..20 {
        let target = if i % 2 == 0 { "manual_hot" } else { "manual_cold" };
        let (code, body) = switch_mode(&disc, target, false)?;
        if code != 200 {
            stop_readers.store(true, Ordering::Relaxed);
            for w in workers {
                let _ = w.join();
            }
            let _ = stop_engine(&shutdown, handle);
            bail!("10a flip {} ({}) failed: HTTP {} {}", i, target, code, body);
        }
    }
    stop_readers.store(true, Ordering::Relaxed);
    for w in workers {
        let _ = w.join();
    }
    let errs = read_errors.load(Ordering::Relaxed);
    let oks = read_ok.load(Ordering::Relaxed);
    if errs > 0 || oks == 0 {
        let _ = stop_engine(&shutdown, handle);
        bail!("10a concurrent reads across 20 flips failed: ok={}, errors={}", oks, errs);
    }

    // 10b: Dirty-drain gate — exclusive-locked dirty file blocks Hot->Cold (409), unlocks -> 200 & flushed
    let (ch, bh) = switch_mode(&disc, "manual_hot", false)?;
    if ch != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("10b ManualHot failed: HTTP {} {}", ch, bh);
    }
    let drain_new = pattern_bytes(32 * 1024, 0x79);
    {
        let mut locked = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(entry_dir.join("drain_test.bin"))?;
        locked.seek(SeekFrom::Start(0))?;
        locked.write_all(&drain_new)?;
        locked.flush()?;
        thread::sleep(Duration::from_millis(150));

        let (c_blk, b_blk) = switch_mode(&disc, "manual_cold", false)?;
        if c_blk != 409 {
            drop(locked);
            let _ = stop_engine(&shutdown, handle);
            bail!("10b expected 409 Conflict while dirty file exclusively locked, got HTTP {} {}", c_blk, b_blk);
        }
    }
    let (c_ok, b_ok) = switch_mode(&disc, "manual_cold", false)?;
    if c_ok != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("10b ManualCold after unlock failed: HTTP {} {}", c_ok, b_ok);
    }
    let cold_flushed = fs::read(cold_dir.join("drain_test.bin"))?;
    if sha256_bytes(&cold_flushed) != sha256_bytes(&drain_new) {
        let _ = stop_engine(&shutdown, handle);
        bail!("10b cold_store/drain_test.bin did not receive byte-exact flushed bytes");
    }

    // 10c: Policy arbitration — ManualCold blocks auto-hot; Auto triggers hot & returns cold; ManualHot resists auto-cold
    let mut blocked_game = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1200"])
        .spawn()?;
    thread::sleep(Duration::from_millis(700));
    let st_mc = get_status(&disc)?;
    let _ = blocked_game.wait();
    if st_mc.entry_mode != "cold" {
        let _ = stop_engine(&shutdown, handle);
        bail!("10c ManualCold failed to block auto-hot (mode={})", st_mc.entry_mode);
    }

    let (ca, ba) = switch_mode(&disc, "auto", false)?;
    if ca != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("10c switch to auto failed: HTTP {} {}", ca, ba);
    }
    let mut auto_game = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1200"])
        .spawn()?;
    let hot_dl = Instant::now() + Duration::from_secs(3);
    let mut saw_hot = false;
    while Instant::now() < hot_dl {
        if get_status(&disc)?.entry_mode == "hot" {
            saw_hot = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = auto_game.wait();
    if !saw_hot {
        let _ = stop_engine(&shutdown, handle);
        bail!("10c Auto policy did not switch to Hot on GUI launch");
    }
    let cold_dl = Instant::now() + Duration::from_secs(6);
    let mut saw_auto_cold = false;
    while Instant::now() < cold_dl {
        if get_status(&disc)?.entry_mode == "cold" {
            saw_auto_cold = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !saw_auto_cold {
        let _ = stop_engine(&shutdown, handle);
        bail!("10c Auto policy did not return to Cold after exit cooldown");
    }

    let (cmh, bmh) = switch_mode(&disc, "manual_hot", false)?;
    if cmh != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("10c ManualHot failed: HTTP {} {}", cmh, bmh);
    }
    thread::sleep(Duration::from_millis(2600));
    let st_mh = get_status(&disc)?;
    stop_engine(&shutdown, handle)?;
    if st_mh.entry_mode != "hot" {
        bail!("10c ManualHot failed to resist auto-cold after cooldown (mode={})", st_mh.entry_mode);
    }

    Ok(format!(
        "10a 20 flips/{} concurrent reads 0 err; 10b dirty-drain 409->200 flushed; 10c ManualCold/Auto/ManualHot arbitration OK",
        oks
    ))
}

fn switch_mode_async(disc: &InstanceDiscovery, policy: &str, force: bool) -> Result<(u16, String)> {
    let body = format!(r#"{{"policy":"{}","force":{}}}"#, policy, force);
    send_ipc_post_json(disc, "/api/actions/set-mode?async=true", &body)
}

fn wait_for_entry_mode(disc: &InstanceDiscovery, target_mode: &str, timeout: Duration) -> Result<StatusSnapshot> {
    let dl = Instant::now() + timeout;
    loop {
        let st = get_status(disc)?;
        if st.entry_mode == target_mode {
            return Ok(st);
        }
        if Instant::now() >= dl {
            bail!(
                "timed out waiting for entry_mode={} (last mode={}, policy={}, active_pids={}, switching={})",
                target_mode,
                st.entry_mode,
                st.entry_policy,
                st.entry_active_pids,
                st.entry_switching
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_switch_seq(disc: &InstanceDiscovery, prev_seq: u64, timeout: Duration) -> Result<StatusSnapshot> {
    let dl = Instant::now() + timeout;
    loop {
        let st = get_status(disc)?;
        if st.entry_switch_seq > prev_seq && st.entry_switching.is_empty() {
            return Ok(st);
        }
        if Instant::now() >= dl {
            bail!(
                "timed out waiting for entry_switch_seq > {} (cur={}, switching={}, mode={})",
                prev_seq,
                st.entry_switch_seq,
                st.entry_switching,
                st.entry_mode
            );
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// Gate 11: 3x3 Lifecycle-Window x Game-Launch Concurrency Matrix (real CFAPI E2E).
///
/// Covers all 9 cells of:
///   Rows:    1) Startup (`init_on_startup` / pre-reconcile),
///            2) `Cold -> Hot` alignment & flip,
///            3) `Hot -> Cold` dirty-drain & flip
///   Columns: Before / During / After game launch.
fn gate11_3x3_lifecycle_concurrency_matrix(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;

    let shared_data = pattern_bytes(128 * 1024, 0x81);
    let shared_sha = sha256_bytes(&shared_data);
    fs::write(cold_dir.join("shared_3x3.bin"), &shared_data)?;

    let pen_data = pattern_bytes(64 * 1024, 0x82);
    fs::write(cold_dir.join("penetration.bin"), &pen_data)?;

    let after_hot_data = pattern_bytes(128 * 1024, 0x83);
    let after_hot_sha = sha256_bytes(&after_hot_data);
    fs::write(cold_dir.join("after_hot.bin"), &after_hot_data)?;

    let after_cold_v1 = pattern_bytes(64 * 1024, 0x84);
    fs::write(cold_dir.join("after_cold.bin"), &after_cold_v1)?;

    let h2c_init = pattern_bytes(64 * 1024, 0x85);
    fs::write(cold_dir.join("h2c_during.bin"), &h2c_init)?;

    let current_exe = std::env::current_exe()?;
    fs::copy(&current_exe, cold_dir.join("fake_game.exe"))?;
    sync_placeholders(cold_dir, sync_dir)?;

    // -------------------------------------------------------------------------
    // Row 1 - Cell 1-Before: Game already running BEFORE engine startup on Hot junction
    // -------------------------------------------------------------------------
    set_junction_target(entry_dir, sync_dir)?;
    let mut g_1b = std::process::Command::new(cold_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "3200"])
        .spawn()
        .context("1-Before: spawn pre-existing fake_game.exe")?;
    thread::sleep(Duration::from_millis(350));

    let cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    let (shutdown1, _ready1, disc1, handle1) = start_engine(cfg.clone())?;
    let st_1b = get_status(&disc1)?;
    if st_1b.entry_mode != "hot" || st_1b.entry_active_pids == 0 {
        let _ = g_1b.kill();
        let _ = g_1b.wait();
        let _ = stop_engine(&shutdown1, handle1);
        bail!(
            "1-Before failed: expected Hot with active_pids>=1 on startup, got mode={}, active_pids={}",
            st_1b.entry_mode,
            st_1b.entry_active_pids
        );
    }
    let _ = g_1b.wait();
    if let Err(e) = wait_for_entry_mode(&disc1, "cold", Duration::from_secs(7)) {
        let _ = stop_engine(&shutdown1, handle1);
        return Err(e.context("1-Before: did not auto-return to Cold after pre-existing game exited"));
    }
    stop_engine(&shutdown1, handle1)?;

    // -------------------------------------------------------------------------
    // Row 1 - Cell 1-During: Game launches DURING startup / initial reconcile window
    // -------------------------------------------------------------------------
    let startup_0_data = pattern_bytes(16 * 1024, 0x91);
    let startup_0_sha = sha256_bytes(&startup_0_data);
    for i in 0..40u32 {
        let payload = if i == 0 {
            startup_0_data.clone()
        } else {
            pattern_bytes(4096, 0x91u8.wrapping_add(i as u8))
        };
        fs::write(cold_dir.join(format!("startup_{:02}.bin", i)), &payload)?;
    }

    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let mut g_1d = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1800"])
        .spawn()
        .context("1-During: spawn fake_game.exe during startup")?;
    let st_1d = match wait_for_entry_mode(&disc, "hot", Duration::from_secs(6)) {
        Ok(s) => s,
        Err(e) => {
            let _ = g_1d.kill();
            let _ = g_1d.wait();
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("1-During: Auto-Hot did not complete during startup"));
        }
    };
    let read_1d = fs::read(entry_dir.join("startup_00.bin"))?;
    let _ = g_1d.wait();
    if sha256_bytes(&read_1d) != startup_0_sha || st_1d.fetch_errors > 0 || st_1d.entry_last_switch_error.is_some() {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "1-During failed: sha_ok={}, fetch_errors={}, switch_err={:?}",
            sha256_bytes(&read_1d) == startup_0_sha,
            st_1d.fetch_errors,
            st_1d.entry_last_switch_error
        );
    }
    if let Err(e) = wait_for_entry_mode(&disc, "cold", Duration::from_secs(7)) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e.context("1-During: did not auto-return to Cold"));
    }

    // -------------------------------------------------------------------------
    // Row 1 - Cell 1-After: Game launches AFTER startup settled in Cold
    // -------------------------------------------------------------------------
    let st_pre_1a = get_status(&disc)?;
    let prev_auto_hot = st_pre_1a.entry_auto_hot_count;
    let mut g_1a = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1500"])
        .spawn()
        .context("1-After: spawn fake_game.exe")?;
    let st_1a = match wait_for_entry_mode(&disc, "hot", Duration::from_secs(4)) {
        Ok(s) => s,
        Err(e) => {
            let _ = g_1a.kill();
            let _ = g_1a.wait();
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("1-After: Auto-Hot did not trigger"));
        }
    };
    let _ = g_1a.wait();
    if st_1a.entry_auto_hot_count <= prev_auto_hot {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "1-After failed: entry_auto_hot_count did not increment ({} -> {})",
            prev_auto_hot,
            st_1a.entry_auto_hot_count
        );
    }
    if let Err(e) = wait_for_entry_mode(&disc, "cold", Duration::from_secs(7)) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e.context("1-After: did not return to Cold"));
    }

    // -------------------------------------------------------------------------
    // Row 2 - Cell 2-Before: Cold-mode penetration BEFORE Cold -> Hot, then clean Auto-Hot
    // -------------------------------------------------------------------------
    let (c_mc, b_mc) = switch_mode(&disc, "manual_cold", false)?;
    if c_mc != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("2-Before: ManualCold failed: HTTP {} {}", c_mc, b_mc);
    }
    let pen_read = fs::read(sync_dir.join("penetration.bin"))?;
    if sha256_bytes(&pen_read) != sha256_bytes(&pen_data) {
        let _ = stop_engine(&shutdown, handle);
        bail!("2-Before: direct sync_root penetration read SHA mismatch");
    }
    let st_pen = get_status(&disc)?;
    if !st_pen.cold_penetration_active || st_pen.cold_penetration_requests == 0 || st_pen.cold_penetration_pid.is_none() {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "2-Before: Cold-Mode Penetration not recorded (active={}, reqs={}, pid={:?})",
            st_pen.cold_penetration_active,
            st_pen.cold_penetration_requests,
            st_pen.cold_penetration_pid
        );
    }
    let (c_au, b_au) = switch_mode(&disc, "auto", false)?;
    if c_au != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("2-Before: switch back to auto failed: HTTP {} {}", c_au, b_au);
    }
    let mut g_2b = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1400"])
        .spawn()
        .context("2-Before: spawn fake_game.exe")?;
    let st_2b = match wait_for_entry_mode(&disc, "hot", Duration::from_secs(4)) {
        Ok(s) => s,
        Err(e) => {
            let _ = g_2b.kill();
            let _ = g_2b.wait();
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("2-Before: failed to transition to Hot"));
        }
    };
    let _ = g_2b.wait();
    if st_2b.cold_penetration_active {
        let _ = stop_engine(&shutdown, handle);
        bail!("2-Before: cold_penetration_active should be false once in Hot mode");
    }
    if let Err(e) = wait_for_entry_mode(&disc, "cold", Duration::from_secs(7)) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e.context("2-Before: did not return to Cold"));
    }

    // -------------------------------------------------------------------------
    // Row 2 - Cell 2-During: Concurrent game launch + reads DURING Cold -> Hot alignment/flip
    // -------------------------------------------------------------------------
    let c2h_last_data = pattern_bytes(16 * 1024, 0xA5);
    let c2h_last_sha = sha256_bytes(&c2h_last_data);
    for i in 0..40u32 {
        let payload = if i == 39 {
            c2h_last_data.clone()
        } else {
            pattern_bytes(4096, 0xA0u8.wrapping_add(i as u8))
        };
        fs::write(cold_dir.join(format!("c2h_{:02}.bin", i)), &payload)?;
    }
    thread::sleep(Duration::from_millis(200));

    let stop_r = Arc::new(AtomicBool::new(false));
    let r_errs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r_oks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let stop = Arc::clone(&stop_r);
        let errs = Arc::clone(&r_errs);
        let oks = Arc::clone(&r_oks);
        let p = entry_dir.join("shared_3x3.bin");
        readers.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match fs::read(&p) {
                    Ok(buf) if sha256_bytes(&buf) == shared_sha => {
                        oks.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        errs.fetch_add(1, Ordering::Relaxed);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        }));
    }

    let prev_seq_2d = get_status(&disc)?.entry_switch_seq;
    let (c_2d, b_2d) = switch_mode_async(&disc, "manual_hot", false)?;
    if c_2d != 202 && c_2d != 200 {
        stop_r.store(true, Ordering::Relaxed);
        for w in readers {
            let _ = w.join();
        }
        let _ = stop_engine(&shutdown, handle);
        bail!("2-During: async ManualHot failed: HTTP {} {}", c_2d, b_2d);
    }
    let mut g_2d = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1500"])
        .spawn()
        .context("2-During: spawn fake_game.exe during Cold->Hot flip")?;
    let st_2d = wait_for_switch_seq(&disc, prev_seq_2d, Duration::from_secs(10));
    stop_r.store(true, Ordering::Relaxed);
    for w in readers {
        let _ = w.join();
    }
    let _ = g_2d.wait();
    let st_2d = match st_2d {
        Ok(s) => s,
        Err(e) => {
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("2-During: Cold->Hot switch did not complete"));
        }
    };
    let errs_2d = r_errs.load(Ordering::Relaxed);
    let oks_2d = r_oks.load(Ordering::Relaxed);
    let c2h_check = fs::read(entry_dir.join("c2h_39.bin"))?;
    if st_2d.entry_mode != "hot"
        || errs_2d > 0
        || oks_2d == 0
        || sha256_bytes(&c2h_check) != c2h_last_sha
        || st_2d.entry_last_switch_error.is_some()
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "2-During failed: mode={}, oks={}, errs={}, c2h_sha_ok={}, switch_err={:?}",
            st_2d.entry_mode,
            oks_2d,
            errs_2d,
            sha256_bytes(&c2h_check) == c2h_last_sha,
            st_2d.entry_last_switch_error
        );
    }

    // -------------------------------------------------------------------------
    // Row 2 - Cell 2-After: Read & pure 1.0x hydration AFTER Cold -> Hot completes
    // -------------------------------------------------------------------------
    // If try_auto_hot won transition_lock over manual_hot in 2-During, pin ManualHot now
    // so 2-After never races with auto_cold_delay_secs.
    if st_2d.entry_policy != "manual_hot" {
        let (cmh, bmh) = switch_mode(&disc, "manual_hot", false)?;
        if cmh != 200 {
            let _ = stop_engine(&shutdown, handle);
            bail!("2-After: ensure ManualHot failed: HTTP {} {}", cmh, bmh);
        }
    }
    let st_2a_pre = get_status(&disc)?;
    let ah_read = fs::read(entry_dir.join("after_hot.bin"))?;
    let phys_dl = Instant::now() + Duration::from_secs(2);
    let mut ah_phys = get_compressed_file_size(&sync_dir.join("after_hot.bin")).unwrap_or(0);
    while ah_phys < 128 * 1024 && Instant::now() < phys_dl {
        thread::sleep(Duration::from_millis(50));
        ah_phys = get_compressed_file_size(&sync_dir.join("after_hot.bin")).unwrap_or(0);
    }
    let st_2a = get_status(&disc)?;
    let xfer_delta = st_2a.fetch_xfer_bytes.saturating_sub(st_2a_pre.fetch_xfer_bytes);
    if sha256_bytes(&ah_read) != after_hot_sha
        || xfer_delta < 128 * 1024
        || ah_phys < 128 * 1024
        || st_2a.fetch_errors > 0
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "2-After failed: sha_ok={}, xfer_delta={} B, phys={} B, mode={}, fetch_errors={}",
            sha256_bytes(&ah_read) == after_hot_sha,
            xfer_delta,
            ah_phys,
            st_2a.entry_mode,
            st_2a.fetch_errors
        );
    }
    // -------------------------------------------------------------------------
    // Row 3 - Cell 3-Before: Active game in Hot BEFORE Hot -> Cold (Auto skips & ManualCold 409)
    // -------------------------------------------------------------------------
    let (c_3b_auto, b_3b_auto) = switch_mode(&disc, "auto", false)?;
    if c_3b_auto != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("3-Before: switch to auto failed: HTTP {} {}", c_3b_auto, b_3b_auto);
    }
    let mut g_3b = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "3600"])
        .spawn()
        .context("3-Before: spawn active fake_game.exe in Hot")?;
    // Wait for SetWinEventHook to track PID, then wait past auto_cold_delay_secs (2s)
    let pid_dl = Instant::now() + Duration::from_secs(2);
    while Instant::now() < pid_dl {
        if get_status(&disc)?.entry_active_pids > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    thread::sleep(Duration::from_millis(2300));
    let st_3b_idle = get_status(&disc)?;
    let (c_3b_blk, b_3b_blk) = switch_mode(&disc, "manual_cold", false)?;
    let st_3b_blk = get_status(&disc)?;
    let _ = g_3b.wait();
    if st_3b_idle.entry_mode != "hot"
        || c_3b_blk != 409
        || !st_3b_blk.entry_active_pid_blocked
        || st_3b_blk.entry_mode != "hot"
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "3-Before failed: idle_mode={}, manual_cold_http={} ({}), pid_blocked={}, post_mode={}",
            st_3b_idle.entry_mode,
            c_3b_blk,
            b_3b_blk,
            st_3b_blk.entry_active_pid_blocked,
            st_3b_blk.entry_mode
        );
    }

    // -------------------------------------------------------------------------
    // Row 3 - Cell 3-During: New game launches DURING Hot -> Cold dirty-drain flush (post-flush TOCTOU)
    // -------------------------------------------------------------------------
    let (c_3d_mh, b_3d_mh) = switch_mode(&disc, "manual_hot", false)?;
    if c_3d_mh != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("3-During: ManualHot failed: HTTP {} {}", c_3d_mh, b_3d_mh);
    }
    // Stage 24 unlocked 512 KiB dirty files (12 MiB total) so wb.flush_now_sync genuinely
    // spends hundreds of ms streaming + sync_all() to HDD while a new game launches mid-flush.
    let h2c_new = pattern_bytes(512 * 1024, 0xBB);
    let h2c_new_sha = sha256_bytes(&h2c_new);
    for i in 0..24u32 {
        fs::write(entry_dir.join(format!("h2c_during_{:02}.bin", i)), &h2c_new)?;
    }
    fs::write(entry_dir.join("h2c_during.bin"), &h2c_new)?;

    let prev_seq_3d = get_status(&disc)?.entry_switch_seq;
    let (c_3d_async, b_3d_async) = switch_mode_async(&disc, "manual_cold", false)?;
    if c_3d_async != 202 && c_3d_async != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("3-During: async ManualCold failed: HTTP {} {}", c_3d_async, b_3d_async);
    }
    // Launch a new game immediately while wb.flush_now_sync is draining to HDD
    let mut g_3d = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "2600"])
        .spawn()
        .context("3-During: spawn fake_game.exe mid-flush")?;

    let st_3d = wait_for_switch_seq(&disc, prev_seq_3d, Duration::from_secs(15));
    let _ = g_3d.wait();
    let st_3d = match st_3d {
        Ok(s) => s,
        Err(e) => {
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("3-During: async ManualCold did not finish"));
        }
    };
    let h2c_cold_bytes = fs::read(cold_dir.join("h2c_during.bin"))?;
    if st_3d.entry_mode != "hot"
        || !st_3d.entry_active_pid_blocked
        || sha256_bytes(&h2c_cold_bytes) != h2c_new_sha
    {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "3-During post-flush TOCTOU guard failed: mode={}, pid_blocked={}, flushed_sha_ok={}, err={:?}",
            st_3d.entry_mode,
            st_3d.entry_active_pid_blocked,
            sha256_bytes(&h2c_cold_bytes) == h2c_new_sha,
            st_3d.entry_last_switch_error
        );
    }

    // -------------------------------------------------------------------------
    // Row 3 - Cell 3-After: Clean Hot -> Cold, Cold-side update, then clean re-entry to Hot
    // -------------------------------------------------------------------------
    let (c_3a_cold, b_3a_cold) = switch_mode(&disc, "manual_cold", false)?;
    if c_3a_cold != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("3-After: ManualCold after game exit failed: HTTP {} {}", c_3a_cold, b_3a_cold);
    }
    let after_cold_v2 = pattern_bytes(64 * 1024, 0xCC);
    let after_cold_v2_sha = sha256_bytes(&after_cold_v2);
    thread::sleep(Duration::from_millis(1200));
    fs::write(cold_dir.join("after_cold.bin"), &after_cold_v2)?;
    thread::sleep(Duration::from_millis(250));

    let (c_3a_auto, b_3a_auto) = switch_mode(&disc, "auto", false)?;
    if c_3a_auto != 200 {
        let _ = stop_engine(&shutdown, handle);
        bail!("3-After: switch to auto failed: HTTP {} {}", c_3a_auto, b_3a_auto);
    }
    let mut g_3a = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1500"])
        .spawn()
        .context("3-After: spawn fake_game.exe after Hot->Cold")?;
    let st_3a = match wait_for_entry_mode(&disc, "hot", Duration::from_secs(4)) {
        Ok(s) => s,
        Err(e) => {
            let _ = g_3a.kill();
            let _ = g_3a.wait();
            let _ = stop_engine(&shutdown, handle);
            return Err(e.context("3-After: Auto-Hot re-entry failed"));
        }
    };
    let ac_read = fs::read(entry_dir.join("after_cold.bin"))?;
    let _ = g_3a.wait();
    if sha256_bytes(&ac_read) != after_cold_v2_sha || st_3a.wb_errors > 0 || st_3a.fetch_errors > 0 {
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "3-After failed: v2_sha_ok={}, wb_errors={}, fetch_errors={}",
            sha256_bytes(&ac_read) == after_cold_v2_sha,
            st_3a.wb_errors,
            st_3a.fetch_errors
        );
    }
    if let Err(e) = wait_for_entry_mode(&disc, "cold", Duration::from_secs(7)) {
        let _ = stop_engine(&shutdown, handle);
        return Err(e.context("3-After: final Auto-Cold return failed"));
    }

    stop_engine(&shutdown, handle)?;

    Ok(format!(
        "3x3 matrix 9/9 PASS (1-Before/During/After startup, 2-Before pen/During {} reads 0 err/After xfer={} B, 3-Before 409/During post-flush TOCTOU/After v2 re-entry)",
        oks_2d, xfer_delta
    ))
}

pub fn run_scenario_test(
    hdd_sandbox: &Path,
    ssd_sync_root: &Path,
    vhdx_sync_root: Option<&Path>,
    gate_filter: Option<u8>,
) -> Result<()> {
    let cold_dir = hdd_sandbox.join("cold");
    let entry_dir = hdd_sandbox.join("entry");
    let sync_dir = ssd_sync_root.to_path_buf();

    println!("=== TideCache Extended Scenario Verification ===");
    println!(
        "Sandbox: cold={}, entry={}, sync={}",
        cold_dir.display(),
        entry_dir.display(),
        sync_dir.display()
    );
    if let Some(v) = vhdx_sync_root {
        println!("VHDX Sync Root (Gate 8): {}", v.display());
    }

    type GateFn = fn(&Path, &Path, &Path) -> Result<String>;
    let gates: &[(u8, &str, GateFn)] = &[
        (1, "Locked-File Writeback & DeferredLocked", gate1_locked_writeback_deferred),
        (2, "ColdStoreWatcher + SelfWriteSuppressor Anti-Echo", gate2_cold_watcher_self_write_suppressor),
        (3, "Passthrough Existing Non-Empty Dir Migration", gate3_passthrough_existing_dir_migration),
        (4, "Phase 11 Foolproofing (force=true + ExternalDrift)", gate4_foolproofing_force_and_drift),
        (5, "RamReadCache & cldflt.sys 327 Self-Healing Gate", gate5_waf_and_ram_cache_gate),
        (6, "File Truncate (128K->4K->0B) & Cold Truncate", gate6_truncate_and_zero_byte_lifecycle),
        (7, "Cold Incremental Sync, Offline Reconcile & Orphan .tidecache.tmp Isolation", gate7_cold_incremental_sync_and_orphan_tmp),
        (9, "Hard-Kill (TerminateProcess) Hot+Dirty+Tmp Crash Recovery", gate9_hard_kill_hot_dirty_and_tmp_recovery),
        (10, "Concurrent Flips, Dirty-Drain Gate & Policy Arbitration", gate10_concurrent_flips_dirty_drain_and_policy_arbitration),
        (11, "3x3 Lifecycle-Window x Game-Launch Concurrency Matrix", gate11_3x3_lifecycle_concurrency_matrix),
    ];

    let mut passed = 0usize;
    let mut skipped = 0usize;
    let mut failed: Vec<(u8, String, String)> = Vec::new();

    for &(id, name, func) in gates {
        if let Some(f) = gate_filter {
            if f != id {
                continue;
            }
        }
        println!("\n[Scenario Gate {}] {}...", id, name);
        let t0 = Instant::now();
        match func(&cold_dir, &entry_dir, &sync_dir) {
            Ok(detail) => {
                passed += 1;
                println!(
                    "[Scenario Gate {}] PASS ({:.2}s) - {}",
                    id,
                    t0.elapsed().as_secs_f64(),
                    detail
                );
            }
            Err(e) => {
                let msg = format!("{:#}", e);
                println!(
                    "[Scenario Gate {}] FAIL ({:.2}s) - {}",
                    id,
                    t0.elapsed().as_secs_f64(),
                    msg
                );
                failed.push((id, name.to_string(), msg));
            }
        }
    }

    // Gate 8: VHDX disk_guard low-space emergency preserving dirty files
    if gate_filter.is_none() || gate_filter == Some(8) {
        let name = "VHDX disk_guard Low-Space Reclamation Preserving Dirty Files";
        println!("\n[Scenario Gate 8] {}...", name);
        if let Some(vhdx_dir) = vhdx_sync_root {
            let t0 = Instant::now();
            match gate8_vhdx_disk_guard_protects_dirty(&cold_dir, &entry_dir, vhdx_dir) {
                Ok(detail) => {
                    passed += 1;
                    println!(
                        "[Scenario Gate 8] PASS ({:.2}s) - {}",
                        t0.elapsed().as_secs_f64(),
                        detail
                    );
                }
                Err(e) => {
                    let msg = format!("{:#}", e);
                    println!(
                        "[Scenario Gate 8] FAIL ({:.2}s) - {}",
                        t0.elapsed().as_secs_f64(),
                        msg
                    );
                    failed.push((8, name.to_string(), msg));
                }
            }
        } else {
            skipped += 1;
            println!("[Scenario Gate 8] SKIP - pass --vhdx-sync-root <V:\\sync_guard> on a mounted small VHDX");
        }
    }

    cleanup_sandbox(hdd_sandbox, &cold_dir, &entry_dir, &sync_dir);

    println!(
        "\n=== Scenario Summary: {} passed, {} skipped, {} failed ===",
        passed,
        skipped,
        failed.len()
    );
    if !failed.is_empty() {
        for (id, name, msg) in &failed {
            println!("  FAIL Gate {} ({}): {}", id, name, msg);
        }
        bail!("{} scenario gate(s) failed", failed.len());
    }
    Ok(())
}
