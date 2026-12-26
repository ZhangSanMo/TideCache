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
use crate::entry::{get_junction_target, normalize_win_path, set_junction_target};
use crate::ipc::{send_ipc_post_json, send_ipc_request, InstanceDiscovery, StatusSnapshot};
use crate::placeholder::{get_compressed_file_size, is_placeholder_in_sync, sync_placeholders};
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
    cfg.entry.ignore_exes = vec!["*updater*.exe".to_string()];
    cfg.entry.passthrough_dirs = Vec::new();
    cfg.entry.use_usn_sync = false;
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
    let _ = fs::remove_file(usn_temp_state_file(sync_dir));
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
    let _ = fs::remove_file(usn_temp_state_file(sync_dir));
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
    let phys_b_before = get_compressed_file_size(&sync_b)?;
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

    Ok("3a clean OldLogs migrated (0 dirty/wb, preexisting intact); 3b DirtyLogs migration refused & unsynced file preserved".to_string())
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

/// Gate 5: Phase 9/10 WAF <= 1.5x & RamReadCache automated regression gate (4K Seq + 4K Sparse).
fn gate5_waf_and_ram_cache_gate(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let seq_len = 2 * 1024 * 1024;    // 2 MiB (512 x 4 KiB sequential reads)
    let sparse_len = 1024 * 1024;     // 1 MiB (4 x 4 KiB sparse reads spaced 256 KiB apart -> max 4 x 64 KiB NTFS sparse units)
    let seq_data = pattern_bytes(seq_len, 0x71);
    let sparse_data = pattern_bytes(sparse_len, 0x72);
    fs::write(cold_dir.join("wad_seq.bin"), &seq_data)?;
    fs::write(cold_dir.join("sparse_4k.bin"), &sparse_data)?;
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
    let snap = get_status(&disc)?;
    let sparse_phys = get_compressed_file_size(&sync_dir.join("sparse_4k.bin"))?;
    stop_engine(&shutdown, handle)?;

    let app_logical_read_bytes = (seq_len + 4 * 4096) as u64;
    let logical_waf = snap.fetch_xfer_bytes as f64 / app_logical_read_bytes as f64;
    let sparse_xfer = snap
        .top_fetch_paths
        .iter()
        .find(|p| p.rel_path.eq_ignore_ascii_case("sparse_4k.bin"))
        .map(|p| p.xfer_bytes)
        .unwrap_or(0);

    if snap.fetch_errors != 0 {
        bail!("fetch_errors={} (expected 0)", snap.fetch_errors);
    }
    if snap.fetch_waf > 1.50 || logical_waf > 1.50 {
        bail!(
            "WAF regression: fetch_waf={:.2}x, logical_waf={:.2}x > 1.50x (app_read={} B, req={} B, xfer={} B, align_pad={} B, ra={} B)",
            snap.fetch_waf,
            logical_waf,
            app_logical_read_bytes,
            snap.fetch_req_bytes,
            snap.fetch_xfer_bytes,
            snap.fetch_align_pad_bytes,
            snap.fetch_readahead_bytes
        );
    }
    if sparse_phys > 512 * 1024 || sparse_xfer > 256 * 1024 {
        bail!(
            "5b sparse_4k.bin snowballed: phys={} B, xfer={} B on 1 MiB file (only 16 KiB read)",
            sparse_phys,
            sparse_xfer
        );
    }
    if snap.ram_cache_hits == 0 {
        bail!(
            "RamReadCache did not activate on 2 MiB 4K sequential stream (ram_cache_hits=0, requests={})",
            snap.fetch_requests
        );
    }

    Ok(format!(
        "waf={:.2}x, logical_waf={:.2}x (<=1.50x), sparse_phys={} B / xfer={} B, ram_hits={}, errors=0",
        snap.fetch_waf, logical_waf, sparse_phys, sparse_xfer, snap.ram_cache_hits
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

/// Gate 7: `use_usn_sync = true` alignment path + orphaned `.tidecache.tmp` isolation on restart.
fn gate7_usn_sync_and_orphan_tmp_isolation(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    let base_data = pattern_bytes(32 * 1024, 0x91);
    let tmp_garbage = pattern_bytes(16 * 1024, 0xEE);
    fs::write(cold_dir.join("usn_base.bin"), &base_data)?;
    // Simulate a crash-leftover .tidecache.tmp on cold_store
    fs::write(cold_dir.join(".usn_base.bin.tidecache.tmp"), &tmp_garbage)?;
    sync_placeholders(cold_dir, sync_dir)?;

    // Run 1: First Cold -> Hot (establishes USN cursor on disk & aligns, isolating orphan .tidecache.tmp)
    let mut cfg1 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg1.entry.use_usn_sync = true;
    let (shutdown1, _ready1, disc1, handle1) = start_engine(cfg1)?;

    let (c1, b1) = switch_mode(&disc1, "manual_hot", false)?;
    if c1 != 200 {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7 first ManualHot failed: HTTP {} {}", c1, b1);
    }
    let st1 = get_status(&disc1)?;
    if sync_dir.join(".usn_base.bin.tidecache.tmp").exists() {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7b orphan .tidecache.tmp leaked into sync_root as a placeholder!");
    }
    let read_base = fs::read(sync_dir.join("usn_base.bin"))?;
    if sha256_bytes(&read_base) != sha256_bytes(&base_data) {
        let _ = stop_engine(&shutdown1, handle1);
        bail!("7b usn_base.bin corrupted by orphan .tidecache.tmp");
    }
    // Cleanly stop engine (returns to Cold) so Run 2 starts with `needs_startup_reconcile = true`
    stop_engine(&shutdown1, handle1)?;

    // Run 2: Restart with 0 HDD changes -> Cold -> Hot MUST enter `run_alignment_reconcile_locked`
    //        and exercise the USN Journal check (fast-skipping full reconcile when elevated/USN active).
    let mut cfg2 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg2.entry.use_usn_sync = true;
    let (shutdown2, _ready2, disc2, handle2) = start_engine(cfg2)?;
    let (c2, b2) = switch_mode(&disc2, "manual_hot", false)?;
    if c2 != 200 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!("7 Run 2 ManualHot (USN fast-skip) failed: HTTP {} {}", c2, b2);
    }
    let st2 = get_status(&disc2)?;
    if st1.entry_usn_checked_count == 0 || st2.entry_usn_checked_count == 0 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!(
            "7a USN Journal was NEVER queried (run1_checked={}, run2_checked={}) — check usn_state_file or admin elevation",
            st1.entry_usn_checked_count,
            st2.entry_usn_checked_count
        );
    }
    if st2.entry_usn_fast_skip_count == 0 || st2.last_reconcile.is_some() {
        let _ = stop_engine(&shutdown2, handle2);
        bail!(
            "7a USN fast-skip did NOT skip reconcile on 0-change restart (fast_skip={}, last_reconcile={:?})",
            st2.entry_usn_fast_skip_count,
            st2.last_reconcile
        );
    }

    // Flip Cold -> modify & add on cold_store -> Hot (Cold-mode ReadDirectoryChangesW incremental path queue!)
    let (c4, b4) = switch_mode(&disc2, "manual_cold", false)?;
    if c4 != 200 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!("7 second ManualCold failed: HTTP {} {}", c4, b4);
    }
    let updated_data = pattern_bytes(48 * 1024, 0x92);
    let added_data = pattern_bytes(24 * 1024, 0x93);
    fs::write(cold_dir.join("usn_base.bin"), &updated_data)?;
    fs::write(cold_dir.join("usn_added.bin"), &added_data)?;
    // Brief wait so ColdStoreWatcher delivers the ReadDirectoryChangesW events before Cold -> Hot
    thread::sleep(Duration::from_millis(250));

    let (c5, b5) = switch_mode(&disc2, "manual_hot", false)?;
    if c5 != 200 {
        let _ = stop_engine(&shutdown2, handle2);
        bail!("7 ManualHot (after Cold edits under watcher) failed: HTTP {} {}", c5, b5);
    }
    let st3 = get_status(&disc2)?;
    let read_upd = fs::read(sync_dir.join("usn_base.bin"))?;
    let read_add = fs::read(sync_dir.join("usn_added.bin"))?;
    stop_engine(&shutdown2, handle2)?;

    if st3.last_reconcile.is_none() || st3.entry_cold_incremental_count == 0 {
        bail!(
            "7a Cold-mode incremental path queue did not run (cold_incr={}, last_reconcile={:?})",
            st3.entry_cold_incremental_count,
            st3.last_reconcile
        );
    }
    if sha256_bytes(&read_upd) != sha256_bytes(&updated_data) {
        bail!("7a Cold-mode incremental sync missed updated usn_base.bin");
    }
    if sha256_bytes(&read_add) != sha256_bytes(&added_data) {
        bail!("7a Cold-mode incremental sync missed newly added usn_added.bin");
    }

    // Run 3: Offline modifications while TideCache is CLOSED (update + add + delete) ->
    //        Restart MUST replay ONLY the changed paths via NTFS USN Journal incremental replay!
    let offline_v3 = pattern_bytes(40 * 1024, 0x94);
    let offline_new = pattern_bytes(20 * 1024, 0x95);
    fs::write(cold_dir.join("usn_base.bin"), &offline_v3)?;
    fs::write(cold_dir.join("usn_offline.bin"), &offline_new)?;
    fs::remove_file(cold_dir.join("usn_added.bin"))?;

    let mut cfg3 = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg3.entry.use_usn_sync = true;
    let (shutdown3, _ready3, disc3, handle3) = start_engine(cfg3)?;
    let (c6, b6) = switch_mode(&disc3, "manual_hot", false)?;
    if c6 != 200 {
        let _ = stop_engine(&shutdown3, handle3);
        bail!("7 Run 3 ManualHot (USN offline incremental) failed: HTTP {} {}", c6, b6);
    }
    let st4 = get_status(&disc3)?;
    let read_v3 = fs::read(sync_dir.join("usn_base.bin"))?;
    let read_off = fs::read(sync_dir.join("usn_offline.bin"))?;
    let deleted_gone = !sync_dir.join("usn_added.bin").exists();
    stop_engine(&shutdown3, handle3)?;

    if st4.entry_usn_incremental_count == 0 {
        bail!(
            "7a USN offline incremental replay did NOT run (usn_checked={}, usn_incr={}, fast_skip={})",
            st4.entry_usn_checked_count,
            st4.entry_usn_incremental_count,
            st4.entry_usn_fast_skip_count
        );
    }
    if sha256_bytes(&read_v3) != sha256_bytes(&offline_v3) {
        bail!("7a USN offline incremental replay missed updated usn_base.bin");
    }
    if sha256_bytes(&read_off) != sha256_bytes(&offline_new) {
        bail!("7a USN offline incremental replay missed newly added usn_offline.bin");
    }
    if !deleted_gone {
        bail!("7a USN offline incremental replay missed deleted usn_added.bin");
    }

    Ok(format!(
        "7a USN verified (fast_skip={}, usn_incr={}, cold_incr={}); 7b orphan .tidecache.tmp isolated",
        st2.entry_usn_fast_skip_count,
        st4.entry_usn_incremental_count,
        st3.entry_cold_incremental_count
    ))
}

/// Gate 8: Real small-VHDX `disk_guard` low-space emergency breaking through TBW Hard freeze,
/// `max_cache_mb`, and `min_residency_secs`, while strictly protecting `[pin]` and dirty files.
fn gate8_vhdx_disk_guard_breaks_tbw_hard(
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

    // Use 3 x 2 MiB files (6 MiB total -> disk_guard target low_bytes = 3 MiB).
    // Hydrate `pinned.pin` and `dirty_edit.bin` FIRST (oldest last_access!) and `normal_a.bin` LAST:
    // even after evicting `normal_a.bin` (2 MiB), remaining physical = 4 MiB > 3 MiB, so eviction
    // MUST explicitly confront and skip both `[pin]` and `dirty` rather than stopping early!
    let sz = 2 * 1024 * 1024usize;
    let data_pin = pattern_bytes(sz, 0xA3);
    let data_dirty = pattern_bytes(sz, 0xA4);
    let data_a = pattern_bytes(sz, 0xA1);
    fs::write(cold_dir.join("pinned.pin"), &data_pin)?;
    fs::write(cold_dir.join("dirty_edit.bin"), &data_dirty)?;
    fs::write(cold_dir.join("normal_a.bin"), &data_a)?;
    sync_placeholders(cold_dir, vhdx_sync_dir)?;

    let rules_path = cold_dir
        .parent()
        .unwrap_or(cold_dir)
        .join("gate8_rules.toml");
    fs::write(&rules_path, "[pin]\nextensions = [\".pin\"]\n")?;

    let mut cfg = make_base_config(entry_dir, cold_dir, vhdx_sync_dir);
    cfg.mount.rules_file = Some(rules_path.clone());
    cfg.cache.max_cache_mb = 500; // Way above 6 MiB so normal watermark NEVER triggers
    cfg.cache.high_watermark = 85;
    cfg.cache.low_watermark = 50;
    cfg.cache.min_residency_secs = 3600; // 1h residency lock
    cfg.tbw.daily_budget_mb = 1; // 1 MiB budget -> hydrating 6 MiB enters TBW Hard freeze!
    cfg.writeback.debounce_ms = 60_000; // Keep dirty_edit.bin dirty during eviction check

    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let (c_hot, b_hot) = switch_mode(&disc, "manual_hot", false)?;
    if c_hot != 200 {
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
        bail!("ManualHot failed: HTTP {} {}", c_hot, b_hot);
    }

    // Hydrate pinned & dirty FIRST (oldest last_access), normal_a LAST -> triggers TBW Hard freeze
    let _ = fs::read(vhdx_sync_dir.join("pinned.pin"))?;
    thread::sleep(Duration::from_millis(30));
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

    let st_hard = get_status(&disc)?;
    let dirty_is_unsync = !is_placeholder_in_sync(&vhdx_sync_dir.join("dirty_edit.bin")).unwrap_or(true);
    if st_hard.tbw_level != "hard" {
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
        bail!("expected tbw_level == hard, got {}", st_hard.tbw_level);
    }
    if st_hard.dirty_pending == 0 && !dirty_is_unsync {
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
        bail!("Gate 8 precondition failed: dirty_edit.bin is neither dirty_pending nor NOT_IN_SYNC");
    }

    // Step 1: With plenty of free space (> 5%), trigger evict -> MUST evict 0 files
    let (ce1, be1) = send_ipc_request(&disc, "POST", "/api/actions/evict")?;
    if ce1 != 200 && ce1 != 202 {
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
        bail!("first evict returned HTTP {} {}", ce1, be1);
    }
    thread::sleep(Duration::from_millis(600));
    let phys_a_before = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    if phys_a_before < sz as u64 {
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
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
        let _ = fs::remove_file(&rules_path);
        bail!("balloon fill did not reach is_volume_critically_low == true");
    }

    // Step 3: Trigger evict -> disk_guard MUST break through TBW Hard + max_cache_mb + min_residency
    let (ce2, be2) = send_ipc_request(&disc, "POST", "/api/actions/evict")?;
    if ce2 != 200 && ce2 != 202 {
        let _ = fs::remove_file(&balloon_path);
        let _ = stop_engine(&shutdown, handle);
        let _ = fs::remove_file(&rules_path);
        bail!("emergency evict returned HTTP {} {}", ce2, be2);
    }
    let dl = Instant::now() + Duration::from_secs(5);
    let mut phys_a_after = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    while Instant::now() < dl && phys_a_after > 0 {
        thread::sleep(Duration::from_millis(100));
        phys_a_after = get_compressed_file_size(&vhdx_sync_dir.join("normal_a.bin"))?;
    }
    let phys_pin_after = get_compressed_file_size(&vhdx_sync_dir.join("pinned.pin"))?;
    let phys_dirty_after = get_compressed_file_size(&vhdx_sync_dir.join("dirty_edit.bin"))?;

    // Release balloon space and verify evicted normal file re-hydrates byte-exact
    let _ = fs::remove_file(&balloon_path);
    let rehyd_ok = if phys_a_after == 0 {
        sha256_file(&vhdx_sync_dir.join("normal_a.bin"))? == sha256_bytes(&data_a)
    } else {
        false
    };

    stop_engine(&shutdown, handle)?;
    let _ = fs::remove_file(&rules_path);
    let _ = unregister_sync_root(vhdx_sync_dir);
    let _ = fs::remove_dir_all(vhdx_sync_dir);

    if phys_a_after > 0 {
        bail!(
            "disk_guard failed to break TBW Hard freeze (normal_a={})",
            phys_a_after
        );
    }
    if phys_pin_after < sz as u64 {
        bail!("disk_guard violated [pin] immunity (pinned.pin phys={})", phys_pin_after);
    }
    if phys_dirty_after < sz as u64 {
        bail!("disk_guard violated dirty immunity (dirty_edit.bin phys={})", phys_dirty_after);
    }
    if !rehyd_ok {
        bail!("evicted normal file failed byte-exact re-hydration after balloon cleanup");
    }

    Ok(format!(
        "VHDX {} MiB <5% broke TBW Hard (normal_a=0 B); oldest pinned={} B & dirty={} B actively protected; re-hydration SHA OK",
        total_now / (1024 * 1024),
        phys_pin_after,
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

/// Gate 10: Phase 12 Smart Auto-Switch, Safe Update Retreat (locked .tmp guard + small .log tolerance),
/// Path A Auto-Return Hot, and Phase 12B Auto-Passthrough Junction activation + one-click revoke.
fn gate10_phase12_smart_auto_switch(
    cold_dir: &Path,
    entry_dir: &Path,
    sync_dir: &Path,
) -> Result<String> {
    prepare_fresh_sandbox(cold_dir, entry_dir, sync_dir)?;
    fs::create_dir_all(cold_dir.join("Logs\\Patch"))?;
    fs::write(cold_dir.join("base.txt"), b"phase12_gate10")?;
    register_sync_root(sync_dir)?;

    let mut cfg = make_base_config(entry_dir, cold_dir, sync_dir);
    cfg.entry.smart_auto_hot = true;
    cfg.entry.retreat_write_mb = 4;
    cfg.entry.auto_passthrough_threshold_mb = 4;
    cfg.entry.auto_cold_delay_secs = 2;

    let (shutdown, _ready, disc, handle) = start_engine(cfg)?;
    let res: Result<String> = (|| {
        let s0 = get_status(&disc)?;
        if s0.entry_mode != "cold" || !s0.smart_auto_hot {
            bail!(
                "expected initial cold + smart_auto_hot=true, got mode={} smart={}",
                s0.entry_mode,
                s0.smart_auto_hot
            );
        }

        // 1. Track current PID & Auto-Hot.
        let pid = std::process::id();
        let (c_trk, b_trk) = send_ipc_request(
            &disc,
            "POST",
            &format!("/api/actions/track-pid?pid={}&auto_hot=true", pid),
        )?;
        if c_trk != 200 {
            bail!("track-pid failed HTTP {}: {}", c_trk, b_trk);
        }
        let s1 = get_status(&disc)?;
        if s1.entry_mode != "hot" {
            bail!("expected hot after track-pid auto_hot, got {}", s1.entry_mode);
        }

        // 2. Exclusive-locked large (>= 5 MiB) patch.tmp blocks Update Retreat even under a 5 MiB write burst.
        let mut tmp_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(entry_dir.join("patch.tmp"))
            .context("open patch.tmp")?;
        tmp_handle
            .write_all(&pattern_bytes(6 * 1024 * 1024, 0x5C))
            .context("write 6 MiB to locked patch.tmp")?;
        tmp_handle.flush().context("flush patch.tmp")?;
        fs::create_dir_all(entry_dir.join("Logs\\Patch"))
            .context("create_dir_all Logs\\Patch in entry")?;
        let chunk1 = pattern_bytes(5 * 1024 * 1024, 0x3A);
        let chunk1_hash = sha256_bytes(&chunk1);
        fs::write(entry_dir.join("Logs\\Patch\\chunk1.bin"), &chunk1)
            .context("write chunk1.bin")?;
        // Wait past the 3.5s retreat drain timeout + poll interval so try_update_retreat
        // genuinely hits BlockedByLockedNonLog and enters its 15s retry backoff.
        thread::sleep(Duration::from_millis(5000));
        let s_blk = get_status(&disc)?;
        if s_blk.entry_mode != "hot" || !s_blk.update_retreat_state.is_empty() {
            bail!(
                "expected locked patch.tmp to block Update Retreat, but mode={} retreat={}",
                s_blk.entry_mode,
                s_blk.update_retreat_state
            );
        }
        drop(tmp_handle);

        // 3. Keep an exclusive-locked small (< 5 MiB) .log open; after the 15s backoff expires,
        //    a fresh 5 MiB burst triggers safe Update Retreat -> ColdUpdating!
        let log_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(entry_dir.join("launcher.log"))
            .context("open launcher.log")?;
        // Wait for the 15s backoff from the blocked retreat to clear, then emit a fresh 5 MiB burst.
        thread::sleep(Duration::from_secs(16));
        let chunk2 = pattern_bytes(5 * 1024 * 1024, 0x7C);
        let chunk2_hash = sha256_bytes(&chunk2);
        fs::write(entry_dir.join("Logs\\Patch\\chunk2.bin"), &chunk2)
            .context("write chunk2.bin")?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut retreated = false;
        while Instant::now() < deadline {
            let st = get_status(&disc)?;
            if st.entry_mode == "cold" && st.update_retreat_state == "cold_updating" {
                retreated = true;
                break;
            }
            thread::sleep(Duration::from_millis(400));
        }
        if !retreated {
            let st = get_status(&disc)?;
            bail!(
                "Update Retreat did not enter cold_updating (mode={}, retreat={}, dirty={})",
                st.entry_mode,
                st.update_retreat_state,
                st.dirty_pending
            );
        }
        drop(log_handle);
        if sha256_file(&cold_dir.join("Logs\\Patch\\chunk1.bin"))
            .context("sha256 cold chunk1.bin")? != chunk1_hash
            || sha256_file(&cold_dir.join("Logs\\Patch\\chunk2.bin"))
                .context("sha256 cold chunk2.bin")? != chunk2_hash
        {
            bail!("cold_store SHA-256 mismatch after Update Retreat flush");
        }

        // 4. Path A: Cold quiet 8s with live tracked PID -> automatic return Hot.
        let ret_deadline = Instant::now() + Duration::from_secs(16);
        let mut returned_hot = false;
        while Instant::now() < ret_deadline {
            let st = get_status(&disc)?;
            if st.entry_mode == "hot" && st.update_retreat_state.is_empty() {
                returned_hot = true;
                break;
            }
            thread::sleep(Duration::from_millis(400));
        }
        if !returned_hot {
            let st = get_status(&disc)?;
            bail!(
                "Path A auto-return Hot did not complete (mode={}, retreat={})",
                st.entry_mode,
                st.update_retreat_state
            );
        }

        // 5. Phase 12B: Cold transition activates Logs\Patch NTFS Junction, then one-click revoke removes it safely.
        let (c_mc, b_mc) = send_ipc_request(&disc, "POST", "/api/actions/set-mode?policy=manual_cold&force=true")?;
        if c_mc != 200 {
            bail!("manual_cold failed HTTP {}: {}", c_mc, b_mc);
        }
        let s_cold = get_status(&disc)?;
        if !s_cold.auto_passthrough_dirs.iter().any(|d| d.eq_ignore_ascii_case("Logs\\Patch")) {
            bail!(
                "expected Logs\\Patch in auto_passthrough_dirs, got {:?}",
                s_cold.auto_passthrough_dirs
            );
        }
        if !crate::entry::is_reparse_point(&sync_dir.join("Logs\\Patch")) {
            bail!("sync_dir\\Logs\\Patch is not an NTFS Junction reparse point");
        }
        let (c_rev, b_rev) = send_ipc_post_json(
            &disc,
            "/api/actions/remove-auto-passthrough",
            r#"{"dir":"Logs\\Patch"}"#,
        )?;
        if c_rev != 200 {
            bail!("remove-auto-passthrough failed HTTP {}: {}", c_rev, b_rev);
        }
        let s_rev = get_status(&disc)?;
        if !s_rev.auto_passthrough_dirs.is_empty() {
            bail!("auto_passthrough_dirs not empty after revoke: {:?}", s_rev.auto_passthrough_dirs);
        }
        if crate::entry::is_reparse_point(&sync_dir.join("Logs\\Patch")) {
            bail!("sync_dir\\Logs\\Patch still a reparse point after revoke");
        }
        if sha256_file(&cold_dir.join("Logs\\Patch\\chunk1.bin"))? != chunk1_hash {
            bail!("cold_store file damaged after auto-passthrough revoke");
        }

        Ok("locked .tmp blocked retreat -> small .log tolerated & retreated to cold_updating (SHA-256 exact) -> Path A returned Hot -> Logs\\Patch auto-passthrough Junction activated & one-click revoked cleanly".to_string())
    })();

    let _ = stop_engine(&shutdown, handle);
    let _ = unregister_sync_root(sync_dir);
    res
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
        (5, "WAF <= 1.5x & RamReadCache Regression Gate", gate5_waf_and_ram_cache_gate),
        (6, "File Truncate (128K->4K->0B) & Cold Truncate", gate6_truncate_and_zero_byte_lifecycle),
        (7, "USN Sync Alignment & Orphan .tidecache.tmp Isolation", gate7_usn_sync_and_orphan_tmp_isolation),
        (9, "Hard-Kill (TerminateProcess) Hot+Dirty+Tmp Crash Recovery", gate9_hard_kill_hot_dirty_and_tmp_recovery),
        (10, "Phase 12 Smart Auto-Switch, Update Retreat & Auto-Passthrough", gate10_phase12_smart_auto_switch),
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

    // Gate 8: VHDX disk_guard low-space emergency breaking TBW Hard freeze
    if gate_filter.is_none() || gate_filter == Some(8) {
        let name = "VHDX disk_guard Low-Space Breaks TBW Hard Freeze";
        println!("\n[Scenario Gate 8] {}...", name);
        if let Some(vhdx_dir) = vhdx_sync_root {
            let t0 = Instant::now();
            match gate8_vhdx_disk_guard_breaks_tbw_hard(&cold_dir, &entry_dir, vhdx_dir) {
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
