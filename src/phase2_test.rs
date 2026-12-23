use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::placeholder::{get_compressed_file_size, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

const MIB: u64 = 1024 * 1024;
const SANDBOX_MARKER: &str = ".sandbox";

fn ensure_safe_sandbox(path: &Path) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(SANDBOX_MARKER) {
        bail!("Safety guard: refusing path outside .sandbox: {}", path.display());
    }
    Ok(())
}

fn write_deterministic_file(path: &Path, size_bytes: u64, seed: u8) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = File::create(path)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut written = 0u64;
    let mut block_idx = 0u64;
    while written < size_bytes {
        let to_write = ((size_bytes - written) as usize).min(buf.len());
        for (i, b) in buf[..to_write].iter_mut().enumerate() {
            *b = seed
                .wrapping_add((block_idx as u8).wrapping_mul(31))
                .wrapping_add((i as u8).wrapping_mul(17));
        }
        f.write_all(&buf[..to_write])?;
        written += to_write as u64;
        block_idx += 1;
    }
    f.sync_all()?;
    Ok(())
}

fn sha256_range(path: &Path, offset: u64, len: u64) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for sha256_range", path.display()))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            bail!("unexpected EOF in {} at {}", path.display(), offset + (len - remaining));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

fn sha256_file(path: &Path) -> Result<String> {
    let len = fs::metadata(path)?.len();
    sha256_range(path, 0, len)
}

struct MountHandle {
    child: Child,
    stop_file: PathBuf,
    evict_trigger: PathBuf,
}

impl MountHandle {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        exe: &Path,
        cold_store: &Path,
        sync_root: &Path,
        stop_file: PathBuf,
        evict_trigger: PathBuf,
        max_cache_mb: u64,
        high_wm: u8,
        low_wm: u8,
        min_residency_secs: u64,
        freq_cooldown_ms: u64,
        daily_tbw_budget_mb: u64,
        rules_file: Option<&Path>,
        enable_writeback: bool,
    ) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
        let _ = fs::remove_file(&evict_trigger);
        let _ = fs::remove_file(evict_trigger.with_extension("done"));

        let mut cmd = Command::new(exe);
        cmd.arg("mount")
            .arg("--cold-store")
            .arg(cold_store)
            .arg("--sync-root")
            .arg(sync_root)
            .arg("--workers")
            .arg("4")
            .arg("--stop-file")
            .arg(&stop_file)
            .arg("--evict-trigger")
            .arg(&evict_trigger)
            .arg("--evict-interval-secs")
            .arg("3600") // Test drives eviction deterministically via trigger
            .arg("--max-cache-mb")
            .arg(max_cache_mb.to_string())
            .arg("--high-watermark")
            .arg(high_wm.to_string())
            .arg("--low-watermark")
            .arg(low_wm.to_string())
            .arg("--min-residency-secs")
            .arg(min_residency_secs.to_string())
            .arg("--freq-cooldown-ms")
            .arg(freq_cooldown_ms.to_string())
            .arg("--daily-tbw-budget-mb")
            .arg(daily_tbw_budget_mb.to_string());

        if enable_writeback {
            cmd.arg("--enable-writeback")
                .arg("--debounce-ms")
                .arg("60000"); // Long debounce so dirty file stays dirty during Gate 3 eviction
        }
        if let Some(rf) = rules_file {
            cmd.arg("--rules-file").arg(rf);
        }

        let child = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn mount child")?;

        thread::sleep(Duration::from_millis(700));
        Ok(Self {
            child,
            stop_file,
            evict_trigger,
        })
    }

    fn trigger_evict(&self) -> Result<String> {
        let done = self.evict_trigger.with_extension("done");
        let _ = fs::remove_file(&done);
        fs::write(&self.evict_trigger, b"go")?;
        for _ in 0..60 {
            if done.exists() {
                let text = fs::read_to_string(&done)?;
                let _ = fs::remove_file(&done);
                return Ok(text.trim().to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("timed out waiting for evict trigger response");
    }

    fn stop_gracefully(mut self) -> Result<()> {
        let _ = fs::write(&self.stop_file, b"stop");
        for _ in 0..80 {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_file(&self.stop_file);
                let _ = fs::remove_file(&self.evict_trigger);
                let _ = fs::remove_file(self.evict_trigger.with_extension("done"));
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        bail!("mount child did not exit gracefully");
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        let _ = fs::write(&self.stop_file, b"stop");
        for _ in 0..30 {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_file(&self.stop_file);
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_kv_u64(line: &str, key: &str) -> Option<u64> {
    let prefix = format!("{}=", key);
    for tok in line.split_whitespace() {
        if let Some(val) = tok.strip_prefix(&prefix) {
            return val.parse::<u64>().ok();
        }
    }
    None
}

fn parse_kv_bool(line: &str, key: &str) -> Option<bool> {
    let prefix = format!("{}=", key);
    for tok in line.split_whitespace() {
        if let Some(val) = tok.strip_prefix(&prefix) {
            return val.parse::<bool>().ok();
        }
    }
    None
}

fn prepare_sync_root(cold_store: &Path, sync_root: &Path) -> Result<()> {
    let _ = unregister_sync_root(sync_root);
    if sync_root.exists() {
        fs::remove_dir_all(sync_root)?;
    }
    fs::create_dir_all(sync_root)?;
    register_sync_root(sync_root)?;
    sync_placeholders(cold_store, sync_root)?;
    Ok(())
}

pub fn run_phase2_test(sandbox_dir: &Path) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;

    let cold_store = sandbox_dir.join("cold_store");
    let big_rel = PathBuf::from("games").join("pak0").join("world_1024mb.pak");
    let cold_big = cold_store.join(&big_rel);
    if !cold_big.exists() {
        bail!(
            "Missing reusable 1 GiB file at {}. Run Phase 0 1024 MiB POC once first.",
            cold_big.display()
        );
    }

    let p2_cold = sandbox_dir.join("cold_store_p2");
    let sync_root = sandbox_dir.join("sync_root_p2");
    let rules_path = sandbox_dir.join("p2_rules.toml");
    let stop_file = sandbox_dir.join(".p2_mount.stop");
    let evict_trig = sandbox_dir.join(".p2_evict.trig");
    let exe = std::env::current_exe()?;

    if p2_cold.exists() {
        fs::remove_dir_all(&p2_cold)?;
    }
    fs::create_dir_all(&p2_cold)?;

    // Small 4 MiB deterministic fixtures (24 MiB total — minimal SSD TBW)
    write_deterministic_file(&p2_cold.join("file_a.bin"), 4 * MIB, 1)?;
    write_deterministic_file(&p2_cold.join("file_b.bin"), 4 * MIB, 2)?;
    write_deterministic_file(&p2_cold.join("file_c.bin"), 4 * MIB, 3)?;
    write_deterministic_file(&p2_cold.join("pinned").join("keep.pin"), 4 * MIB, 4)?;
    write_deterministic_file(&p2_cold.join("dirty_save.bin"), 4 * MIB, 5)?;
    write_deterministic_file(&p2_cold.join("temp.nocache"), 4 * MIB, 6)?;

    fs::write(
        &rules_path,
        r#"
[pin]
extensions = ["pin"]
paths = ["pinned/"]

[never_cache]
extensions = ["nocache"]
paths = ["temp/"]
"#,
    )?;

    println!("=== TideCache Phase 2 Integration Verification ===");

    let run_res = (|| -> Result<()> {
        // ============================================================
        // Gate 1: Watermark Hysteresis Eviction (max=12 MiB, high=80%, low=50%)
        // ============================================================
        println!("[P2 Gate 1] Testing watermark hysteresis eviction (max=12 MiB, high=80%, low=50%)...");
        prepare_sync_root(&p2_cold, &sync_root)?;
        {
            let mount = MountHandle::spawn(
                &exe, &p2_cold, &sync_root, stop_file.clone(), evict_trig.clone(),
                12, 80, 50, 0, 500, 0, None, false,
            )?;

            let exp_a = sha256_file(&p2_cold.join("file_a.bin"))?;
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;
            thread::sleep(Duration::from_millis(60));
            let _ = sha256_file(&sync_root.join("file_b.bin"))?;
            thread::sleep(Duration::from_millis(60));
            let _ = sha256_file(&sync_root.join("file_c.bin"))?;

            let res = mount.trigger_evict()?;
            println!("[P2 Gate 1] Evict result: {}", res);
            let triggered = parse_kv_bool(&res, "triggered").unwrap_or(false);
            let after = parse_kv_u64(&res, "after").unwrap_or(u64::MAX);
            let evicted = parse_kv_u64(&res, "evicted").unwrap_or(0);
            if !triggered || evicted < 2 || after > 6 * MIB {
                bail!("Gate 1 FAILED: expected triggered=true, evicted>=2, after<=6 MiB, got: {}", res);
            }

            // Re-hydrate oldest evicted file_a.bin and verify 100% SHA-256
            let got_a = sha256_file(&sync_root.join("file_a.bin"))?;
            if got_a != exp_a {
                bail!("Gate 1 FAILED: re-hydrated file_a.bin SHA-256 mismatch!");
            }
            mount.stop_gracefully()?;
        }
        println!("[P2 Gate 1] PASS - Watermark eviction reclaimed below low watermark & re-hydration verified");

        // ============================================================
        // Gate 2: S3-FIFO Scan-Pollution Resistance + Minimum Residency
        // ============================================================
        println!("[P2 Gate 2] Testing S3-FIFO scan resistance + min residency (max=14 MiB, high=80%, low=60%, min_res=3s)...");
        prepare_sync_root(&p2_cold, &sync_root)?;
        {
            let mount = MountHandle::spawn(
                &exe, &p2_cold, &sync_root, stop_file.clone(), evict_trig.clone(),
                14, 80, 60, 3, 400, 0, None, false,
            )?;

            // 1) Make file_a.bin HOT (Main queue): read first 256 KiB, wait > 400ms cooldown,
            // then read tail 2 MiB (far past 1 MiB readahead so a real second FETCH_DATA fires),
            // and finally hydrate the full file.
            let _ = sha256_range(&sync_root.join("file_a.bin"), 0, 256 * 1024)?;
            thread::sleep(Duration::from_millis(550));
            let _ = sha256_range(&sync_root.join("file_a.bin"), 2 * MIB, 2 * MIB)?;
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;

            // 2) Make file_b.bin ONE-HIT SCAN (Small queue): single contiguous read
            let _ = sha256_file(&sync_root.join("file_b.bin"))?;

            // Wait > 3s so both file_a (Main) and file_b (Small) pass min_residency
            thread::sleep(Duration::from_millis(3200));

            // 3) Hydrate file_c.bin FRESH (< 3s residency -> must be protected!)
            let _ = sha256_file(&sync_root.join("file_c.bin"))?;

            // Total = 12 MiB >= 11.2 MiB (80% of 14 MiB). Low = 8.4 MiB (60%).
            let res = mount.trigger_evict()?;
            println!("[P2 Gate 2] Evict result: {}", res);
            let phys_hot = get_compressed_file_size(&sync_root.join("file_a.bin"))?;
            let phys_scan = get_compressed_file_size(&sync_root.join("file_b.bin"))?;
            let phys_fresh = get_compressed_file_size(&sync_root.join("file_c.bin"))?;
            let skipped_res = parse_kv_u64(&res, "residency").unwrap_or(0);

            if phys_scan != 0 || phys_hot == 0 || phys_fresh == 0 || skipped_res == 0 {
                bail!(
                    "Gate 2 FAILED: expected scan=0, hot>0, fresh>0, residency>=1; got hot={}, scan={}, fresh={}, res={}",
                    phys_hot, phys_scan, phys_fresh, res
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P2 Gate 2] PASS - S3-FIFO evicted one-hit scan file first; hot Main & fresh min-residency files preserved");

        // ============================================================
        // Gate 3: Pin Rules & Dirty File Immunity
        // ============================================================
        println!("[P2 Gate 3] Testing Pin rules, NeverCache priority & dirty file immunity...");
        prepare_sync_root(&p2_cold, &sync_root)?;
        {
            let mount = MountHandle::spawn(
                &exe, &p2_cold, &sync_root, stop_file.clone(), evict_trig.clone(),
                12, 80, 50, 0, 500, 0, Some(&rules_path), true,
            )?;

            let sync_pin = sync_root.join("pinned").join("keep.pin");
            let sync_dirty = sync_root.join("dirty_save.bin");
            let sync_nocache = sync_root.join("temp.nocache");

            // Hydrate all 3 (12 MiB total)
            let _ = sha256_file(&sync_pin)?;
            let _ = sha256_file(&sync_dirty)?;
            let _ = sha256_file(&sync_nocache)?;

            // Modify dirty_save.bin in place -> becomes NotInSync & tracked dirty
            {
                let mut f = fs::OpenOptions::new().write(true).open(&sync_dirty)?;
                f.seek(SeekFrom::Start(0))?;
                f.write_all(b"DIRTY-USER-SAVE-DATA")?;
                f.sync_all()?;
            }
            thread::sleep(Duration::from_millis(200));

            let res = mount.trigger_evict()?;
            println!("[P2 Gate 3] Evict result: {}", res);

            let phys_pin = get_compressed_file_size(&sync_pin)?;
            let phys_dirty = get_compressed_file_size(&sync_dirty)?;
            let phys_nocache = get_compressed_file_size(&sync_nocache)?;
            let skipped_pin = parse_kv_u64(&res, "pinned").unwrap_or(0);
            let skipped_dirty = parse_kv_u64(&res, "dirty").unwrap_or(0);

            if phys_nocache != 0 || phys_pin == 0 || phys_dirty == 0 || skipped_pin == 0 || skipped_dirty == 0 {
                bail!(
                    "Gate 3 FAILED: expected nocache=0, pin>0, dirty>0, skipped_pin>=1, skipped_dirty>=1; got pin={}, dirty={}, nocache={}, res={}",
                    phys_pin, phys_dirty, phys_nocache, res
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P2 Gate 3] PASS - NeverCache evicted to 0 B; Pin & dirty files 100% protected");

        // ============================================================
        // Gate 4: Daily TBW Write Budget Throttling (reusing 1 GiB file)
        // ============================================================
        println!("[P2 Gate 4] Testing daily TBW write budget throttling (budget=2 MiB on reused 1 GiB file)...");
        prepare_sync_root(&cold_store, &sync_root)?;
        {
            let mount = MountHandle::spawn(
                &exe, &cold_store, &sync_root, stop_file.clone(), evict_trig.clone(),
                0, 85, 70, 0, 500, 2, None, false,
            )?;

            let sync_big = sync_root.join(&big_rel);

            // Stream 1: 12 x 256 KiB (3 MiB) sequential at 100 MiB -> crosses 2 MiB TBW budget
            for i in 0..12u64 {
                let off = 100 * MIB + i * 256 * 1024;
                let exp = sha256_range(&cold_big, off, 256 * 1024)?;
                let got = sha256_range(&sync_big, off, 256 * 1024)?;
                if got != exp {
                    bail!("Gate 4 stream 1 segment {} SHA-256 mismatch", i);
                }
            }
            let snap1 = mount.trigger_evict()?;
            let coal1 = parse_kv_u64(&snap1, "seq_coalesced").unwrap_or(0);
            let tbw1 = parse_kv_u64(&snap1, "tbw_written").unwrap_or(0);
            let exceeded1 = parse_kv_bool(&snap1, "tbw_exceeded").unwrap_or(false);
            println!("[P2 Gate 4] After stream 1: seq_coalesced={} tbw_written={} exceeded={}", coal1, tbw1, exceeded1);

            if !exceeded1 || tbw1 < 2 * MIB {
                bail!("Gate 4 FAILED: expected TBW budget exceeded after 3 MiB read, got: {}", snap1);
            }

            // Stream 2: 8 x 256 KiB (2 MiB) sequential at 300 MiB -> readahead MUST be disabled (seq_coalesced frozen)
            for i in 0..8u64 {
                let off = 300 * MIB + i * 256 * 1024;
                let exp = sha256_range(&cold_big, off, 256 * 1024)?;
                let got = sha256_range(&sync_big, off, 256 * 1024)?;
                if got != exp {
                    bail!("Gate 4 stream 2 segment {} SHA-256 mismatch", i);
                }
            }
            let snap2 = mount.trigger_evict()?;
            let coal2 = parse_kv_u64(&snap2, "seq_coalesced").unwrap_or(0);
            let tbw2 = parse_kv_u64(&snap2, "tbw_written").unwrap_or(0);
            println!("[P2 Gate 4] After stream 2: seq_coalesced={} tbw_written={}", coal2, tbw2);

            if coal2 != coal1 {
                bail!(
                    "Gate 4 FAILED: sequential readahead was not suppressed after TBW budget exceeded ({} -> {})",
                    coal1, coal2
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P2 Gate 4] PASS - TBW budget throttled sequential readahead (delta=0) while keeping reads 100% intact");

        Ok(())
    })();

    // Clean up temporary Phase 2 fixtures (leaving world_1024mb.pak intact!)
    let _ = unregister_sync_root(&sync_root);
    if sync_root.exists() {
        let _ = fs::remove_dir_all(&sync_root);
    }
    if p2_cold.exists() {
        let _ = fs::remove_dir_all(&p2_cold);
    }
    let _ = fs::remove_file(&rules_path);
    let _ = fs::remove_file(&stop_file);
    let _ = fs::remove_file(&evict_trig);
    let _ = fs::remove_file(evict_trig.with_extension("done"));

    run_res?;
    println!("=== ALL 4 PHASE-2 GATES PASSED ===");
    Ok(())
}
