use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::TideConfig;
use crate::engine::{run_mount_engine, MountRuntimeArgs, ReadyHandle};
use crate::entry::{get_junction_target, normalize_win_path, set_junction_target};
use crate::ipc::{send_ipc_post_json, send_ipc_request, InstanceDiscovery, StatusSnapshot};
use crate::placeholder::{get_compressed_file_size, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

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

fn wait_hydrated(path: &Path, min_bytes: u64) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let phys = get_compressed_file_size(path)?;
        if phys >= min_bytes || Instant::now() >= deadline {
            return Ok(phys);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn get_status(disc: &InstanceDiscovery) -> Result<StatusSnapshot> {
    let (code, body) = send_ipc_request(disc, "GET", "/api/status")?;
    if code != 200 {
        bail!("GET /api/status returned HTTP {}: {}", code, body);
    }
    Ok(serde_json::from_str(&body)?)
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
        entry_path: ready.entry_controller.as_ref().map(|e| e.entry_path().to_path_buf()),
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

/// Hidden helper invoked by Gate 4 to create a real top-level Win32 window (triggering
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
        let cls = to_wide("TideCacheP11TestWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let title = to_wide("TideCache P11 Gate4 Window");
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

pub fn run_phase11_test(hdd_sandbox: &Path, ssd_sync_root: &Path) -> Result<()> {
    let cold_dir = hdd_sandbox.join("cold");
    let entry_dir = hdd_sandbox.join("entry");
    let sync_dir = ssd_sync_root.to_path_buf();

    // Clean any leftover fixture
    let _ = unregister_sync_root(&sync_dir);
    let _ = fs::remove_dir(&entry_dir);
    let _ = fs::remove_dir_all(&cold_dir);
    let _ = fs::remove_dir_all(&sync_dir);

    let result = run_gates(&cold_dir, &entry_dir, &sync_dir);

    // Always clean up junctions, sync root registration, and sandbox dirs
    let _ = fs::remove_dir(&entry_dir);
    let _ = fs::remove_dir(sync_dir.join("Logs"));
    let _ = unregister_sync_root(&sync_dir);
    let _ = fs::remove_dir_all(&sync_dir);
    let _ = fs::remove_dir_all(&cold_dir);
    let _ = fs::remove_dir(hdd_sandbox);

    result
}

fn make_test_config(entry_dir: &Path, cold_dir: &Path, sync_dir: &Path) -> TideConfig {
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
    cfg.entry.ignore_exes = vec!["*updater*.exe".to_string()];
    cfg.entry.passthrough_dirs = vec!["Logs".to_string()];
    cfg
}

fn run_gates(cold_dir: &Path, entry_dir: &Path, sync_dir: &Path) -> Result<()> {
    fs::create_dir_all(cold_dir)?;
    fs::create_dir_all(sync_dir)?;

    // Seed initial cold fixtures (256 KiB each)
    let data_a = pattern_bytes(256 * 1024, 0x11);
    let data_b = pattern_bytes(256 * 1024, 0x22);
    let data_d = pattern_bytes(256 * 1024, 0x44);
    fs::write(cold_dir.join("file_a.bin"), &data_a)?;
    fs::write(cold_dir.join("file_b.bin"), &data_b)?;
    fs::write(cold_dir.join("file_d.bin"), &data_d)?;

    register_sync_root(sync_dir)?;
    sync_placeholders(cold_dir, sync_dir)?;

    // =========================================================================
    // GATE 1: Atomic Flip, Cross-Volume CFAPI Hydration, Concurrent Reads, Passthrough
    // =========================================================================
    println!("[P11 Gate 1] Starting engine in Cold mode...");
    let (shutdown, _ready, disc, handle) =
        start_engine(make_test_config(entry_dir, cold_dir, sync_dir))?;

    let st0 = get_status(&disc)?;
    if st0.entry_mode != "cold" {
        bail!("Gate 1 FAIL: expected initial entry_mode=cold, got {}", st0.entry_mode);
    }

    // Write in Cold mode -> 0 B SSD writes, lands directly on HDD
    let cold_write_data = pattern_bytes(64 * 1024, 0x55);
    fs::write(entry_dir.join("cold_direct.bin"), &cold_write_data)?;
    let st_after_cold_write = get_status(&disc)?;
    if st_after_cold_write.fetch_xfer_bytes != 0 || st_after_cold_write.wb_completed != 0 {
        bail!(
            "Gate 1 FAIL: Cold write touched SSD (xfer={}, wb={})",
            st_after_cold_write.fetch_xfer_bytes,
            st_after_cold_write.wb_completed
        );
    }
    if sha256_file(&cold_dir.join("cold_direct.bin"))? != sha256_bytes(&cold_write_data) {
        bail!("Gate 1 FAIL: cold_direct.bin mismatch on HDD");
    }

    // Hold an open read handle on file_a.bin BEFORE flipping Cold -> Hot
    let mut held_cold_handle = File::open(entry_dir.join("file_a.bin"))?;
    let mut head_buf = [0u8; 64];
    held_cold_handle.read_exact(&mut head_buf)?;

    // Flip Cold -> Hot
    let (c_hot, b_hot) =
        send_ipc_post_json(&disc, "/api/actions/set-mode", r#"{"mode":"hot","force":false}"#)?;
    if c_hot != 200 {
        bail!("Gate 1 FAIL: set-mode hot returned HTTP {}: {}", c_hot, b_hot);
    }

    // Verify cross-volume CFAPI hydration through entry_path -> sync_root
    let pre_phys = get_compressed_file_size(&sync_dir.join("file_a.bin"))?;
    if pre_phys != 0 {
        bail!("Gate 1 FAIL: file_a.bin should start dehydrated (got {} B)", pre_phys);
    }
    let read_a = fs::read(entry_dir.join("file_a.bin"))?;
    if sha256_bytes(&read_a) != sha256_bytes(&data_a) {
        bail!("Gate 1 FAIL: file_a.bin SHA-256 mismatch after Hot hydration");
    }
    let post_phys = wait_hydrated(&sync_dir.join("file_a.bin"), 256 * 1024)?;
    if post_phys < 256 * 1024 {
        let st_diag = get_status(&disc)?;
        let jtgt = get_junction_target(entry_dir).ok().flatten();
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "Gate 1 FAIL: file_a.bin did not hydrate on SSD (got {} B; mode={} fetch_req={} fetch_xfer={} entry->{:?})",
            post_phys,
            st_diag.entry_mode,
            st_diag.fetch_requests,
            st_diag.fetch_xfer_bytes,
            jtgt
        );
    }

    // Verify pre-existing cold handle stayed intact & readable
    held_cold_handle.seek(SeekFrom::Start(4096))?;
    let mut held_slice = [0u8; 64];
    held_cold_handle.read_exact(&mut held_slice)?;
    if held_slice != data_a[4096..4160] {
        bail!("Gate 1 FAIL: pre-existing cold handle corrupted after flip");
    }
    drop(held_cold_handle);

    // Verify passthrough_dirs ("Logs") writes directly to HDD even in Hot mode
    fs::write(entry_dir.join("Logs").join("p11.log"), b"zero-tbw-log-line")?;
    if fs::read(cold_dir.join("Logs").join("p11.log"))? != b"zero-tbw-log-line" {
        bail!("Gate 1 FAIL: passthrough_dirs write did not land directly on HDD");
    }

    // 4-thread concurrent reads during 20 rapid Cold <-> Hot flips -> 0 errors & byte-exact content
    let stop_readers = Arc::new(AtomicBool::new(false));
    let read_errs = Arc::new(AtomicUsize::new(0));
    let read_ok = Arc::new(AtomicUsize::new(0));
    let expected_head = Arc::new(data_a[..4096].to_vec());
    let mut readers = Vec::new();
    for _ in 0..4 {
        let sr = Arc::clone(&stop_readers);
        let re = Arc::clone(&read_errs);
        let ro = Arc::clone(&read_ok);
        let exp = Arc::clone(&expected_head);
        let target_file = entry_dir.join("file_a.bin");
        readers.push(thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !sr.load(Ordering::Relaxed) {
                match File::open(&target_file).and_then(|mut f| f.read_exact(&mut buf)) {
                    Ok(()) if buf[..] == exp[..] => {
                        ro.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        re.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    for i in 0..20 {
        let mode = if i % 2 == 0 { "cold" } else { "hot" };
        let payload = format!(r#"{{"mode":"{}","force":false}}"#, mode);
        let (code, body) = send_ipc_post_json(&disc, "/api/actions/set-mode", &payload)?;
        if code != 200 {
            stop_readers.store(true, Ordering::SeqCst);
            bail!("Gate 1 FAIL: flip {} ({}) returned HTTP {}: {}", i, mode, code, body);
        }
    }
    stop_readers.store(true, Ordering::SeqCst);
    for r in readers {
        let _ = r.join();
    }
    let errs = read_errs.load(Ordering::Relaxed);
    let oks = read_ok.load(Ordering::Relaxed);
    if errs > 0 || oks == 0 {
        bail!("Gate 1 FAIL: concurrent reads during 20 flips had errs={} ok={}", errs, oks);
    }
    println!(
        "[P11 Gate 1] PASS (20 atomic flips, {} concurrent reads, 0 errors, hydrated={} B, passthrough OK)",
        oks, post_phys
    );

    // =========================================================================
    // GATE 2: Dirty-Drain Gate on Hot -> Cold
    // =========================================================================
    println!("[P11 Gate 2] Testing Dirty-Drain Gate with exclusive-locked dirty file...");
    // Currently Hot (i=19 was "hot")
    let locked_path = entry_dir.join("locked_save.sav");
    let locked_payload = b"critical-save-data-must-not-be-lost";
    {
        let mut excl = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0) // Exclusive lock!
            .open(&locked_path)?;
        excl.write_all(locked_payload)?;
        excl.flush()?;
        // Give ReadDirectoryChangesW a brief moment to deliver FILE_ACTION_ADDED
        thread::sleep(Duration::from_millis(150));

        let (c_block, b_block) =
            send_ipc_post_json(&disc, "/api/actions/set-mode", r#"{"mode":"cold","force":false}"#)?;
        if c_block != 409 {
            bail!(
                "Gate 2 FAIL: expected 409 Conflict while dirty file locked, got HTTP {}: {}",
                c_block,
                b_block
            );
        }
        let st_blk = get_status(&disc)?;
        if st_blk.entry_mode != "hot" || !st_blk.entry_dirty_blocked {
            bail!(
                "Gate 2 FAIL: expected entry_mode=hot & dirty_blocked=true, got mode={} blocked={}",
                st_blk.entry_mode,
                st_blk.entry_dirty_blocked
            );
        }
    } // Exclusive handle dropped here!

    let (c_ok, b_ok) =
        send_ipc_post_json(&disc, "/api/actions/set-mode", r#"{"mode":"cold","force":false}"#)?;
    if c_ok != 200 {
        bail!("Gate 2 FAIL: retry after unlock failed (HTTP {}): {}", c_ok, b_ok);
    }
    let st_cold = get_status(&disc)?;
    if st_cold.entry_mode != "cold" || st_cold.entry_dirty_blocked {
        bail!("Gate 2 FAIL: expected mode=cold & dirty_blocked=false after drain");
    }
    if fs::read(cold_dir.join("locked_save.sav"))? != locked_payload {
        bail!("Gate 2 FAIL: locked_save.sav did not flush byte-exact to HDD");
    }
    println!("[P11 Gate 2] PASS (409 Conflict while locked -> 200 OK & byte-exact HDD flush after unlock)");

    // =========================================================================
    // GATE 3: Post-Update & Offline-Edit Heat Survival
    // =========================================================================
    println!("[P11 Gate 3] Testing Cold update + offline edit + Hot heat survival...");
    // Flip to Hot and hydrate file_b.bin too (file_a.bin is already hydrated)
    let (c, _) = send_ipc_post_json(&disc, "/api/actions/set-mode", r#"{"mode":"hot","force":false}"#)?;
    if c != 200 {
        bail!("Gate 3 FAIL: switch to Hot failed");
    }
    let st_before_b = get_status(&disc)?;
    let _ = fs::read(entry_dir.join("file_b.bin"))?;
    let st_after_b = get_status(&disc)?;
    let phys_a_pre = wait_hydrated(&sync_dir.join("file_a.bin"), 256 * 1024)?;
    let phys_b_pre = wait_hydrated(&sync_dir.join("file_b.bin"), 256 * 1024)?;
    if phys_a_pre < 256 * 1024 || phys_b_pre < 256 * 1024 {
        let jtgt = get_junction_target(entry_dir).ok().flatten();
        let _ = stop_engine(&shutdown, handle);
        bail!(
            "Gate 3 FAIL: file_a.bin ({} B) / file_b.bin ({} B) should both be hydrated (entry -> {:?}, req {}->{}, xfer {}->{})",
            phys_a_pre,
            phys_b_pre,
            jtgt,
            st_before_b.fetch_requests,
            st_after_b.fetch_requests,
            st_before_b.fetch_xfer_bytes,
            st_after_b.fetch_xfer_bytes
        );
    }

    // Flip to Cold; modify file_b.bin and add file_c.bin directly via entry_path (0 B SSD writes)
    let (c, _) = send_ipc_post_json(&disc, "/api/actions/set-mode", r#"{"mode":"cold","force":false}"#)?;
    if c != 200 {
        bail!("Gate 3 FAIL: switch to Cold failed");
    }
    let st_pre_upd = get_status(&disc)?;
    let data_b_v2 = pattern_bytes(256 * 1024, 0xB2);
    let data_c = pattern_bytes(128 * 1024, 0xC3);
    fs::write(entry_dir.join("file_b.bin"), &data_b_v2)?;
    fs::write(entry_dir.join("file_c.bin"), &data_c)?;
    thread::sleep(Duration::from_millis(200));
    let st_post_upd = get_status(&disc)?;
    if st_post_upd.fetch_xfer_bytes != st_pre_upd.fetch_xfer_bytes {
        bail!("Gate 3 FAIL: Cold update caused SSD hydration writes");
    }

    // Stop engine, modify file_d.bin offline in cold_store, restart in Cold
    stop_engine(&shutdown, handle)?;
    let data_d_v2 = pattern_bytes(256 * 1024, 0xD2);
    fs::write(cold_dir.join("file_d.bin"), &data_d_v2)?;

    let (shutdown2, _ready2, disc2, handle2) =
        start_engine(make_test_config(entry_dir, cold_dir, sync_dir))?;
    let st_boot = get_status(&disc2)?;
    if st_boot.entry_mode != "cold" {
        bail!("Gate 3 FAIL: expected Cold on restart");
    }
    if st_boot.last_reconcile.is_some() {
        bail!("Gate 3 FAIL: idle Cold boot ran eager HDD reconcile!");
    }

    // Flip Cold -> Hot: triggers lazy alignment reconcile
    let (c, b) = send_ipc_post_json(&disc2, "/api/actions/set-mode", r#"{"mode":"hot","force":false}"#)?;
    if c != 200 {
        bail!("Gate 3 FAIL: Cold -> Hot after offline edit failed (HTTP {}): {}", c, b);
    }

    // file_a.bin MUST retain 100% of its hydrated SSD bytes!
    let phys_a = get_compressed_file_size(&sync_dir.join("file_a.bin"))?;
    if phys_a < 256 * 1024 {
        bail!("Gate 3 FAIL: untouched file_a.bin lost hydrated SSD bytes (got {} B)", phys_a);
    }
    // file_b.bin, file_c.bin, file_d.bin MUST be 0 B dehydrated placeholders before reading
    for name in ["file_b.bin", "file_c.bin", "file_d.bin"] {
        let p = get_compressed_file_size(&sync_dir.join(name))?;
        if p != 0 {
            bail!("Gate 3 FAIL: updated/new {} should be 0 B placeholder, got {} B", name, p);
        }
    }
    // And read back 100% SHA-256 byte-exact!
    if sha256_file(&entry_dir.join("file_b.bin"))? != sha256_bytes(&data_b_v2) {
        bail!("Gate 3 FAIL: file_b.bin v2 SHA-256 mismatch");
    }
    if sha256_file(&entry_dir.join("file_c.bin"))? != sha256_bytes(&data_c) {
        bail!("Gate 3 FAIL: file_c.bin SHA-256 mismatch");
    }
    if sha256_file(&entry_dir.join("file_d.bin"))? != sha256_bytes(&data_d_v2) {
        bail!("Gate 3 FAIL: file_d.bin v2 SHA-256 mismatch");
    }
    println!("[P11 Gate 3] PASS (file_a retained {} B SSD heat; B/C/D 0 B placeholders & SHA-256 exact; 0 eager boot scan)", phys_a);

    // =========================================================================
    // GATE 4: Policy Arbitration (ManualCold/ManualHot) + SetWinEventHook Auto-Hot & Auto-Cold
    // =========================================================================
    println!("[P11 Gate 4] Testing ManualCold lock, Auto-Hot (SetWinEventHook), ignore_exes, and Auto-Cold...");
    let (c, _) = send_ipc_post_json(&disc2, "/api/actions/set-mode", r#"{"mode":"cold","force":false}"#)?;
    if c != 200 {
        bail!("Gate 4 FAIL: switch to ManualCold failed");
    }
    let self_exe = std::env::current_exe()?;
    let updater_exe = cold_dir.join("fake_updater.exe");
    let game_exe = cold_dir.join("fake_game.exe");
    fs::copy(&self_exe, &updater_exe)?;
    fs::copy(&self_exe, &game_exe)?;

    // 4.0 ManualCold MUST block auto-hot even for a non-ignored game executable
    let st_locked = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "600"])
        .status()?;
    if !st_locked.success() {
        bail!("Gate 4 FAIL: fake_game.exe (under ManualCold) exited with {:?}", st_locked);
    }
    let st_after_locked = get_status(&disc2)?;
    if st_after_locked.entry_mode != "cold" || st_after_locked.entry_policy != "manual_cold" {
        bail!(
            "Gate 4 FAIL: ManualCold did not block auto-hot (mode={}, policy={})",
            st_after_locked.entry_mode,
            st_after_locked.entry_policy
        );
    }

    // Switch back to Auto policy for automatic switching checks
    let (c_auto, _) = send_ipc_post_json(&disc2, "/api/actions/set-mode", r#"{"policy":"auto","force":false}"#)?;
    if c_auto != 200 {
        bail!("Gate 4 FAIL: switch to Auto policy failed");
    }

    // 4a. Launch ignored updater inside entry_path -> MUST stay Cold
    let st_upd = std::process::Command::new(entry_dir.join("fake_updater.exe"))
        .args(["test-gui-window", "--duration-ms", "600"])
        .status()?;
    if !st_upd.success() {
        bail!("Gate 4 FAIL: fake_updater.exe exited with {:?}", st_upd);
    }
    let st_after_upd = get_status(&disc2)?;
    if st_after_upd.entry_mode != "cold" {
        bail!("Gate 4 FAIL: ignored updater triggered Hot mode!");
    }

    // 4b. Launch real game inside entry_path -> MUST auto-flip to Hot!
    let t_launch = Instant::now();
    let mut game_child = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "1200"])
        .spawn()?;
    let mut flipped_ms = None;
    let poll_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < poll_deadline {
        if get_status(&disc2)?.entry_mode == "hot" {
            flipped_ms = Some(t_launch.elapsed().as_millis());
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = game_child.wait();
    let Some(ms) = flipped_ms else {
        bail!("Gate 4 FAIL: fake_game.exe did not trigger auto-hot via SetWinEventHook");
    };

    // 4c. Wait for auto-cold return after auto_cold_delay_secs=2 (+ 2s poll tick)
    let mut returned_cold = false;
    let cold_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < cold_deadline {
        if get_status(&disc2)?.entry_mode == "cold" {
            returned_cold = true;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    if !returned_cold {
        bail!("Gate 4 FAIL: entry_mode did not auto-return to Cold after game exit");
    }

    // 4d. ManualHot MUST NOT auto-return to Cold even after auto_cold_delay_secs=2
    let (c_mhot, _) = send_ipc_post_json(&disc2, "/api/actions/set-mode", r#"{"policy":"manual_hot","force":false}"#)?;
    if c_mhot != 200 {
        bail!("Gate 4 FAIL: switch to ManualHot failed");
    }
    thread::sleep(Duration::from_millis(4500));
    let st_mhot = get_status(&disc2)?;
    if st_mhot.entry_mode != "hot" || st_mhot.entry_policy != "manual_hot" {
        bail!(
            "Gate 4 FAIL: ManualHot was overridden by auto-cold (mode={}, policy={})",
            st_mhot.entry_mode,
            st_mhot.entry_policy
        );
    }
    println!(
        "[P11 Gate 4] PASS (ManualCold blocked auto-hot; ignore_exes stayed Cold; auto-hot in {} ms; auto-cold returned; ManualHot resisted auto-cold)",
        ms
    );

    // =========================================================================
    // GATE 5: Crash/Reboot Recovery & `tidecache-cli launch`
    // =========================================================================
    println!("[P11 Gate 5] Testing crash/reboot recovery and `tidecache-cli launch`...");
    stop_engine(&shutdown2, handle2)?;

    // Simulate crash while Hot: leave entry_path pointing to sync_root with engine stopped
    set_junction_target(entry_dir, sync_dir)?;
    let (shutdown3, _ready3, disc3, handle3) =
        start_engine(make_test_config(entry_dir, cold_dir, sync_dir))?;
    let st_rec = get_status(&disc3)?;
    if st_rec.entry_mode != "cold" {
        bail!("Gate 5 FAIL: crash recovery did not return stale Hot junction to Cold");
    }
    let jtarget = get_junction_target(entry_dir)?.unwrap_or_default();
    if normalize_win_path(&jtarget) != normalize_win_path(cold_dir) {
        bail!(
            "Gate 5 FAIL: recovered junction points to {} instead of {}",
            jtarget.display(),
            cold_dir.display()
        );
    }

    // Verify `tidecache-cli launch` flips to Hot BEFORE child runs AND keeps Hot via track-pid
    // for a non-GUI child running longer than auto_cold_delay_secs (2s).
    let mut launch_child = std::process::Command::new(&self_exe)
        .arg("launch")
        .arg("--entry")
        .arg(entry_dir)
        .arg("--")
        .args(["cmd", "/c", "ping -n 4 127.0.0.1 >nul"])
        .spawn()?;
    thread::sleep(Duration::from_millis(2400));
    let st_during_launch = get_status(&disc3)?;
    let launch_st = launch_child.wait()?;
    if !launch_st.success() {
        bail!("Gate 5 FAIL: tidecache-cli launch exited with {:?}", launch_st);
    }
    if st_during_launch.entry_mode != "hot" || st_during_launch.entry_active_pids == 0 {
        bail!(
            "Gate 5 FAIL: expected entry_mode=hot & active_pids>=1 during `tidecache-cli launch` (mode={}, active_pids={})",
            st_during_launch.entry_mode,
            st_during_launch.entry_active_pids
        );
    }
    stop_engine(&shutdown3, handle3)?;
    println!("[P11 Gate 5] PASS (stale Hot junction self-healed to Cold; `tidecache-cli launch` held Hot + track-pid across non-GUI child)");

    // =========================================================================
    // GATE 6: Cold/Hot Foolproofing E2E (Active-Process Soft-Gate + Overflow Dirty Rescue)
    // =========================================================================
    println!("[P11 Gate 6] Testing Active-Process Soft-Gate and watcher_overflows fallback dirty rescue...");

    // 6a. Real GUI process running in Hot mode MUST block non-forced ManualCold with 409 + exe name
    let (shutdown4, _ready4, disc4, handle4) =
        start_engine(make_test_config(entry_dir, cold_dir, sync_dir))?;
    let mut game_live = std::process::Command::new(entry_dir.join("fake_game.exe"))
        .args(["test-gui-window", "--duration-ms", "3000"])
        .spawn()?;
    let mut auto_hot_ok = false;
    let hot_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < hot_deadline {
        let s = get_status(&disc4)?;
        if s.entry_mode == "hot" && s.entry_active_pids >= 1 {
            auto_hot_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if !auto_hot_ok {
        let _ = game_live.kill();
        let _ = game_live.wait();
        let _ = stop_engine(&shutdown4, handle4);
        bail!("Gate 6a FAIL: fake_game.exe did not trigger Hot mode with active_pids >= 1");
    }
    let (c_blk, b_blk) =
        send_ipc_post_json(&disc4, "/api/actions/set-mode", r#"{"policy":"manual_cold","force":false}"#)?;
    let st_blk = get_status(&disc4)?;
    let _ = game_live.wait();
    if c_blk != 409 || !b_blk.contains("active processes running") {
        let _ = stop_engine(&shutdown4, handle4);
        bail!(
            "Gate 6a FAIL: expected 409 active processes running, got HTTP {} {}",
            c_blk,
            b_blk
        );
    }
    if st_blk.entry_mode != "hot"
        || !st_blk.entry_active_pid_blocked
        || !st_blk
            .entry_blocked_items
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("fake_game.exe"))
    {
        let _ = stop_engine(&shutdown4, handle4);
        bail!(
            "Gate 6a FAIL: status snapshot did not expose active_pid_blocked / fake_game.exe (mode={}, blocked={}, items={:?})",
            st_blk.entry_mode,
            st_blk.entry_active_pid_blocked,
            st_blk.entry_blocked_items
        );
    }
    stop_engine(&shutdown4, handle4)?;

    // 6b. Real CFAPI NOT_IN_SYNC file missed by ReadDirectoryChangesW + watcher_overflows bump:
    //     ManualCold MUST run scan_dirty_placeholders, flush it to cold_store, and only then flip Cold.
    let overflow_payload = pattern_bytes(32 * 1024, 0xA7);
    let overflow_name = "overflow_rescue.bin";
    if cold_dir.join(overflow_name).exists() {
        bail!("Gate 6b FAIL: test precondition violated ({} already in cold_dir)", overflow_name);
    }

    // Use a long writeback debounce so background writeback cannot race our missed-event simulation.
    let mut cfg5 = make_test_config(entry_dir, cold_dir, sync_dir);
    cfg5.writeback.debounce_ms = 10_000;
    let (shutdown5, ready5, disc5, handle5) = start_engine(cfg5)?;
    let (c_hot5, b_hot5) =
        send_ipc_post_json(&disc5, "/api/actions/set-mode", r#"{"policy":"manual_hot","force":false}"#)?;
    if c_hot5 != 200 {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("Gate 6b FAIL: ManualHot setup failed: HTTP {} {}", c_hot5, b_hot5);
    }
    let ctrl5 = ready5
        .entry_controller
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Gate 6b FAIL: missing entry_controller"))?;

    // Write a real NOT_IN_SYNC file inside sync_dir, wait briefly for the watcher event to land,
    // then drop it from in-memory dirty_tracker + bump watcher_overflows to simulate a lost event.
    fs::write(sync_dir.join(overflow_name), &overflow_payload)?;
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_deadline && !ctrl5.dirty_tracker().is_dirty(overflow_name) {
        thread::sleep(Duration::from_millis(20));
    }
    ctrl5.dirty_tracker().forget_dirty_for_test(overflow_name);

    let pending_before = ctrl5.dirty_tracker().pending_len();
    if pending_before != 0 {
        let _ = stop_engine(&shutdown5, handle5);
        bail!(
            "Gate 6b FAIL: expected 0 in-memory dirty_pending before overflow simulation, got {}",
            pending_before
        );
    }
    if cold_dir.join(overflow_name).exists() {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("Gate 6b FAIL: {} unexpectedly flushed before overflow rescue", overflow_name);
    }
    // Simulate a ReadDirectoryChangesW buffer overflow during Hot mode
    ctrl5
        .dirty_tracker()
        .watcher_overflows
        .fetch_add(1, Ordering::AcqRel);

    let (c_cold, b_cold) =
        send_ipc_post_json(&disc5, "/api/actions/set-mode", r#"{"policy":"manual_cold","force":false}"#)?;
    if c_cold != 200 {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("Gate 6b FAIL: ManualCold after overflow rescue failed: HTTP {} {}", c_cold, b_cold);
    }
    let cold_rescued = cold_dir.join(overflow_name);
    if !cold_rescued.exists() {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("Gate 6b FAIL: overflow_rescue.bin was NOT flushed to cold_store before Hot -> Cold!");
    }
    if sha256_file(&cold_rescued)? != sha256_bytes(&overflow_payload) {
        let _ = stop_engine(&shutdown5, handle5);
        bail!("Gate 6b FAIL: overflow_rescue.bin SHA-256 mismatch on cold_store!");
    }
    stop_engine(&shutdown5, handle5)?;
    println!("[P11 Gate 6] PASS (active GUI app blocked ManualCold with 409 + exe name; watcher_overflows fallback rescued real NOT_IN_SYNC file to cold_store SHA-256 exact)");

    println!("ALL PHASE 11 GATES PASSED!");
    Ok(())
}
