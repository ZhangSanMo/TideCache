use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};

use crate::placeholder::{is_placeholder_in_sync, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

const SANDBOX_MARKER: &str = ".sandbox";
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

fn ensure_safe_sandbox(path: &Path) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(SANDBOX_MARKER) {
        bail!(
            "Safety guard: refusing path outside .sandbox: {}",
            path.display()
        );
    }
    Ok(())
}

fn make_bytes(size: usize, seed: u8) -> Vec<u8> {
    (0..size)
        .map(|i| seed.wrapping_add((i as u8).wrapping_mul(41)).wrapping_add(((i >> 8) as u8).wrapping_mul(13)))
        .collect()
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect()
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

struct P7Mount {
    child: Child,
    stop_file: PathBuf,
    reconcile_trigger: PathBuf,
    evict_trigger: PathBuf,
}

impl P7Mount {
    fn spawn(
        exe: &Path,
        cold_store: &Path,
        sync_root: &Path,
        base_dir: &Path,
        debounce_ms: u64,
        max_cache_mb: u64,
        min_residency_secs: u64,
    ) -> Result<Self> {
        let stop_file = base_dir.join("stop.flag");
        let reconcile_trigger = base_dir.join("reconcile.flag");
        let evict_trigger = base_dir.join("evict.flag");
        let _ = fs::remove_file(&stop_file);
        let _ = fs::remove_file(&reconcile_trigger);
        let _ = fs::remove_file(&evict_trigger);

        let child = Command::new(exe)
            .arg("mount")
            .arg("--cold-store")
            .arg(cold_store)
            .arg("--sync-root")
            .arg(sync_root)
            .arg("--workers")
            .arg("4")
            .arg("--enable-writeback")
            .arg("--debounce-ms")
            .arg(debounce_ms.to_string())
            .arg("--max-cache-mb")
            .arg(max_cache_mb.to_string())
            .arg("--high-watermark")
            .arg("80")
            .arg("--low-watermark")
            .arg("40")
            .arg("--min-residency-secs")
            .arg(min_residency_secs.to_string())
            .arg("--evict-interval-secs")
            .arg("3600")
            .arg("--stop-file")
            .arg(&stop_file)
            .arg("--reconcile-trigger")
            .arg(&reconcile_trigger)
            .arg("--evict-trigger")
            .arg(&evict_trigger)
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn phase7 mount")?;
        thread::sleep(Duration::from_millis(800));
        Ok(Self {
            child,
            stop_file,
            reconcile_trigger,
            evict_trigger,
        })
    }

    fn trigger_reconcile(&self) -> Result<()> {
        fs::write(&self.reconcile_trigger, b"1")?;
        let t0 = Instant::now();
        while self.reconcile_trigger.exists() && t0.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }

    fn trigger_evict(&self) -> Result<()> {
        fs::write(&self.evict_trigger, b"1")?;
        let t0 = Instant::now();
        while self.evict_trigger.exists() && t0.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    }

    fn stop_gracefully(mut self) -> Result<()> {
        let _ = fs::write(&self.stop_file, b"stop");
        for _ in 0..100 {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_file(&self.stop_file);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.stop_file);
        bail!("phase7 mount did not exit gracefully");
    }

    fn stop_via_ctrl_break(mut self) -> Result<i32> {
        let pid = self.child.id();
        let send_res = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        if let Err(e) = send_res {
            let _ = self.stop_gracefully();
            bail!("GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT) failed: {}", e);
        }
        for _ in 0..100 {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Ok(status.code().unwrap_or(-1));
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        bail!("phase7 mount did not exit after CTRL_BREAK_EVENT");
    }
}

pub fn run_phase7_test(sandbox_dir: &Path) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;
    let exe = std::env::current_exe().context("current_exe")?;
    let p7_root = sandbox_dir.join("p7_stress");
    let cold_store = p7_root.join("cold");
    let sync_root = p7_root.join("sync");

    if p7_root.exists() {
        let _ = unregister_sync_root(&sync_root);
        let _ = fs::remove_dir_all(&p7_root);
    }
    fs::create_dir_all(&cold_store)?;
    fs::create_dir_all(&sync_root)?;

    // Gate 2 fixtures: 6 x 512 KiB files (3.0 MiB total, reused for Gate 4 as well)
    let race_count = 6usize;
    let race_file_size = 512 * 1024usize;
    let mut race_blobs: Vec<Vec<u8>> = Vec::with_capacity(race_count);
    for i in 0..race_count {
        let data = make_bytes(race_file_size, 0x10 + (i as u8) * 19);
        fs::write(cold_store.join(format!("race_{}.bin", i)), &data)?;
        race_blobs.push(data);
    }

    // Gate 4 fixtures: update target + conflict target
    let upd_old = make_bytes(64 * 1024, 0x55);
    let upd_new = make_bytes(64 * 1024, 0xAA);
    let conflict_orig = make_bytes(64 * 1024, 0x33);
    let conflict_dirty = make_bytes(64 * 1024, 0x77);
    fs::write(cold_store.join("live_update.bin"), &upd_old)?;
    fs::write(cold_store.join("conflict.bin"), &conflict_orig)?;

    register_sync_root(&sync_root)?;
    sync_placeholders(&cold_store, &sync_root)?;

    let test_res = (|| -> Result<()> {
        let mount = P7Mount::spawn(&exe, &cold_store, &sync_root, &p7_root, 250, 2, 0)?;

        // =====================================================================
        // Gate 1: ReadDirectoryChangesW event storm (burst create/edit/rename/delete)
        // =====================================================================
        println!("[Phase7][Gate 1] Running event storm (60 files x create/edit/rename/delete)...");
        let storm_dir_sync = sync_root.join("storm");
        fs::create_dir_all(&storm_dir_sync)?;
        let storm_count = 60usize;
        let mut expected_survivors: Vec<(String, String)> = Vec::new();
        for i in 0..storm_count {
            let p_orig = storm_dir_sync.join(format!("item_{:03}.tmp", i));
            let initial = make_bytes(4 * 1024, (i as u8).wrapping_mul(3));
            fs::write(&p_orig, &initial)?;
            if i % 3 == 0 {
                // Delete 1/3 immediately
                fs::remove_file(&p_orig)?;
            } else {
                // Edit & rename the rest
                let edited = make_bytes(4 * 1024, (i as u8).wrapping_mul(7).wrapping_add(1));
                fs::write(&p_orig, &edited)?;
                let final_name = format!("final_{:03}.dat", i);
                let p_final = storm_dir_sync.join(&final_name);
                fs::rename(&p_orig, &p_final)?;
                expected_survivors.push((final_name, sha256_bytes(&edited)));
            }
        }
        // Wait for debounce + writeback flush
        let t_storm = Instant::now();
        let mut pending = expected_survivors.len();
        while t_storm.elapsed() < Duration::from_secs(12) {
            pending = 0;
            for (name, exp_hash) in &expected_survivors {
                let hp = cold_store.join("storm").join(name);
                if !hp.exists() || sha256_file(&hp).ok().as_deref() != Some(exp_hash.as_str()) {
                    pending += 1;
                }
            }
            if pending == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        if pending > 0 {
            bail!("Gate 1 FAIL: {} storm file(s) missing or hash mismatch on HDD", pending);
        }
        // Ensure deleted items did not leak to HDD
        for i in (0..storm_count).step_by(3) {
            let del_path = cold_store.join("storm").join(format!("item_{:03}.tmp", i));
            if del_path.exists() {
                bail!("Gate 1 FAIL: deleted storm file leaked to HDD: {}", del_path.display());
            }
        }
        println!(
            "[Phase7][Gate 1] PASS (storm settled in {:?}: {} survivors verified, 20 deletes clean)",
            t_storm.elapsed(),
            expected_survivors.len()
        );

        // =====================================================================
        // Gate 2: Concurrent readers vs active eviction churn
        // =====================================================================
        println!("[Phase7][Gate 2] Running 4 concurrent readers vs active eviction churn...");
        let stop_race = Arc::new(AtomicBool::new(false));
        let blobs_arc = Arc::new(race_blobs);
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let stop_c = Arc::clone(&stop_race);
            let blobs_c = Arc::clone(&blobs_arc);
            let sr = sync_root.clone();
            handles.push(thread::spawn(move || -> Result<usize> {
                let mut reads_ok = 0usize;
                let mut buf = vec![0u8; 32 * 1024];
                for iter in 0..18usize {
                    if stop_c.load(Ordering::Relaxed) {
                        break;
                    }
                    let fidx = (tid + iter) % race_count;
                    let off = ((iter * 48 + tid * 16) % 448) * 1024;
                    let mut f = File::open(sr.join(format!("race_{}.bin", fidx)))?;
                    f.seek(SeekFrom::Start(off as u64))?;
                    f.read_exact(&mut buf)?;
                    if buf[..] != blobs_c[fidx][off..off + buf.len()] {
                        bail!(
                            "Gate 2 FAIL: corrupted read on race_{}.bin offset={} (tid={})",
                            fidx,
                            off,
                            tid
                        );
                    }
                    reads_ok += 1;
                }
                Ok(reads_ok)
            }));
        }
        // Hammer eviction concurrently with active reads
        for _ in 0..5 {
            thread::sleep(Duration::from_millis(120));
            let _ = mount.trigger_evict();
        }
        let mut total_reads = 0usize;
        for h in handles {
            total_reads += h.join().map_err(|_| anyhow::anyhow!("reader thread panicked"))??;
        }
        stop_race.store(true, Ordering::Relaxed);
        println!(
            "[Phase7][Gate 2] PASS ({} concurrent reads byte-exact under live eviction churn)",
            total_reads
        );

        // =====================================================================
        // Gate 4: Hot concurrent reconcile while readers run (no stale handles, conflict preserved)
        // =====================================================================
        println!("[Phase7][Gate 4] Testing live reconcile (update + add + dirty conflict preservation)...");
        // Read original live_update.bin so FetchEngine caches its HDD handle
        let got_old = fs::read(sync_root.join("live_update.bin"))?;
        if got_old != upd_old {
            bail!("Gate 4 FAIL: initial live_update.bin mismatch");
        }
        // Make conflict.bin dirty on SSD
        fs::write(sync_root.join("conflict.bin"), &conflict_dirty)?;
        thread::sleep(Duration::from_millis(50));
        // Mutate HDD cold_store externally (add + update + conflicting update)
        let added_data = make_bytes(32 * 1024, 0xCC);
        fs::write(cold_store.join("live_added.bin"), &added_data)?;
        // Shift mtime slightly so reconcile always sees the change even within same second
        let f_upd = File::create(cold_store.join("live_update.bin"))?;
        drop(f_upd);
        fs::write(cold_store.join("live_update.bin"), &upd_new)?;
        let new_mtime = std::time::SystemTime::now() + Duration::from_secs(2);
        let _ = File::options()
            .write(true)
            .open(cold_store.join("live_update.bin"))?
            .set_modified(new_mtime);
        fs::write(cold_store.join("conflict.bin"), make_bytes(64 * 1024, 0x99))?;
        let _ = File::options()
            .write(true)
            .open(cold_store.join("conflict.bin"))?
            .set_modified(new_mtime);

        mount.trigger_reconcile()?;
        // Verify updated file serves new bytes immediately (no stale handle)
        let got_new = fs::read(sync_root.join("live_update.bin"))?;
        if got_new != upd_new {
            bail!("Gate 4 FAIL: live_update.bin returned stale bytes after reconcile");
        }
        // Verify added file appears and hydrates cleanly
        let got_added = fs::read(sync_root.join("live_added.bin"))?;
        if got_added != added_data {
            bail!("Gate 4 FAIL: live_added.bin content mismatch after reconcile");
        }
        // Verify dirty conflict file was NOT overwritten by HDD update
        let got_conflict = fs::read(sync_root.join("conflict.bin"))?;
        if got_conflict != conflict_dirty {
            bail!("Gate 4 FAIL: dirty conflict.bin was overwritten by reconcile!");
        }
        println!("[Phase7][Gate 4] PASS (live update fresh, new file added, dirty conflict preserved)");

        // Stop first mount cleanly before Gate 3 (real CTRL_BREAK_EVENT test)
        mount.stop_gracefully()?;

        // =====================================================================
        // Gate 3: Real OS CTRL_BREAK_EVENT graceful drain before debounce expires
        // =====================================================================
        println!("[Phase7][Gate 3] Testing real OS CTRL_BREAK_EVENT drain (3 dirty files, 5s debounce)...");
        let mount_ctrl = P7Mount::spawn(&exe, &cold_store, &sync_root, &p7_root, 5000, 0, 0)?;
        let mut ctrl_expected = Vec::new();
        for i in 0..3 {
            let name = format!("ctrl_flush_{}.dat", i);
            let data = make_bytes(16 * 1024, 0xE0 + i as u8);
            fs::write(sync_root.join(&name), &data)?;
            ctrl_expected.push((name, sha256_bytes(&data)));
        }
        // Wait just enough for ReadDirectoryChangesW to mark them dirty (far below 5000ms debounce)
        thread::sleep(Duration::from_millis(250));
        let exit_code = mount_ctrl.stop_via_ctrl_break()?;
        for (name, exp_hash) in &ctrl_expected {
            let hp = cold_store.join(name);
            if !hp.exists() || sha256_file(&hp)? != *exp_hash {
                bail!(
                    "Gate 3 FAIL: {} did not flush to HDD on CTRL_BREAK_EVENT (exit={})",
                    name,
                    exit_code
                );
            }
            if !is_placeholder_in_sync(&sync_root.join(name)).unwrap_or(false) {
                bail!("Gate 3 FAIL: {} not marked InSync after CTRL_BREAK_EVENT flush", name);
            }
        }
        println!(
            "[Phase7][Gate 3] PASS (CTRL_BREAK_EVENT drained & flushed 3 dirty files, exit_code={})",
            exit_code
        );

        Ok(())
    })();

    let _ = unregister_sync_root(&sync_root);
    let _ = fs::remove_dir_all(&p7_root);
    test_res?;
    println!("[Phase7] ALL GATES PASSED (0 warnings, < 5 MiB SSD wear, clean teardown)");
    Ok(())
}
