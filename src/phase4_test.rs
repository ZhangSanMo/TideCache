use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
    FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::placeholder::{get_compressed_file_size, is_placeholder_in_sync, sync_placeholders};
use crate::sync_root::{register_sync_root, to_wide, unregister_sync_root};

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
            bail!(
                "unexpected EOF in {} at {}",
                path.display(),
                offset + (len - remaining)
            );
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

/// Perform an exact 4 KiB unbuffered read (`FILE_FLAG_NO_BUFFERING`) so Windows Cache Manager
/// does not inflate the kernel FETCH_DATA request size beyond 4 KiB.
fn read_unbuffered_4k(path: &Path, offset: u64) -> Result<Vec<u8>> {
    #[repr(C, align(4096))]
    struct Aligned4K([u8; 4096]);

    let path_wide = to_wide(path);
    let mut aligned = Aligned4K([0u8; 4096]);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            (FILE_READ_DATA | FILE_READ_ATTRIBUTES).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING,
            None,
        )
        .with_context(|| format!("CreateFileW(NO_BUFFERING) failed for {}", path.display()))?;

        let seek_res = SetFilePointerEx(handle, offset as i64, None, FILE_BEGIN);
        let mut read_bytes: u32 = 0;
        let read_res = if seek_res.is_ok() {
            ReadFile(handle, Some(&mut aligned.0), Some(&mut read_bytes), None)
        } else {
            seek_res
        };
        let _ = CloseHandle(handle);
        read_res.with_context(|| format!("ReadFile(NO_BUFFERING) failed at {}", offset))?;
        if read_bytes != 4096 {
            bail!("short unbuffered read: {} B", read_bytes);
        }
    }
    Ok(aligned.0.to_vec())
}

struct P4Mount {
    child: Child,
    stop_file: PathBuf,
    evict_trigger: PathBuf,
    reconcile_trigger: PathBuf,
}

impl P4Mount {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        exe: &Path,
        cold_store: &Path,
        sync_root: &Path,
        stop_file: PathBuf,
        evict_trigger: PathBuf,
        reconcile_trigger: PathBuf,
        extra_args: &[String],
    ) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
        let _ = fs::remove_file(&evict_trigger);
        let _ = fs::remove_file(evict_trigger.with_extension("done"));
        let _ = fs::remove_file(&reconcile_trigger);
        let _ = fs::remove_file(reconcile_trigger.with_extension("done"));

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
            .arg("--reconcile-trigger")
            .arg(&reconcile_trigger)
            .arg("--evict-interval-secs")
            .arg("3600");

        for a in extra_args {
            cmd.arg(a);
        }

        let child = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn mount child")?;

        thread::sleep(Duration::from_millis(750));
        Ok(Self {
            child,
            stop_file,
            evict_trigger,
            reconcile_trigger,
        })
    }

    fn trigger_evict(&self) -> Result<String> {
        Self::fire_trigger(&self.evict_trigger)
    }

    fn trigger_reconcile(&self) -> Result<String> {
        Self::fire_trigger(&self.reconcile_trigger)
    }

    fn fire_trigger(trig: &Path) -> Result<String> {
        let done = trig.with_extension("done");
        let _ = fs::remove_file(&done);
        fs::write(trig, b"go")?;
        for _ in 0..80 {
            if done.exists() {
                let text = fs::read_to_string(&done)?;
                let _ = fs::remove_file(&done);
                return Ok(text.trim().to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("timed out waiting for trigger {}", trig.display());
    }

    fn stop_gracefully(mut self) -> Result<()> {
        let _ = fs::write(&self.stop_file, b"stop");
        for _ in 0..80 {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_file(&self.stop_file);
                let _ = fs::remove_file(&self.evict_trigger);
                let _ = fs::remove_file(self.evict_trigger.with_extension("done"));
                let _ = fs::remove_file(&self.reconcile_trigger);
                let _ = fs::remove_file(self.reconcile_trigger.with_extension("done"));
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        bail!("mount child did not exit gracefully");
    }
}

impl Drop for P4Mount {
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

fn parse_kv_str<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{}=", key);
    for tok in line.split_whitespace() {
        if let Some(val) = tok.strip_prefix(&prefix) {
            return Some(val);
        }
    }
    None
}

fn parse_kv_u64(line: &str, key: &str) -> Option<u64> {
    parse_kv_str(line, key)?.parse::<u64>().ok()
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

pub fn run_phase4_test(sandbox_dir: &Path) -> Result<()> {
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

    let p4_cold = sandbox_dir.join("cold_store_p4");
    let sync_root = sandbox_dir.join("sync_root_p4");
    let rules_path = sandbox_dir.join("p4_rules.toml");
    let heat_state = p4_cold.join(".tidecache_heat.state");
    let stop_file = sandbox_dir.join(".p4_mount.stop");
    let evict_trig = sandbox_dir.join(".p4_evict.trig");
    let rec_trig = sandbox_dir.join(".p4_reconcile.trig");
    let exe = std::env::current_exe()?;

    if p4_cold.exists() {
        fs::remove_dir_all(&p4_cold)?;
    }
    fs::create_dir_all(&p4_cold)?;

    // Compact deterministic fixtures (20 MiB total — minimal SSD TBW)
    write_deterministic_file(&p4_cold.join("file_a.bin"), 4 * MIB, 11)?;
    write_deterministic_file(&p4_cold.join("file_b.bin"), 4 * MIB, 12)?;
    write_deterministic_file(&p4_cold.join("file_c.bin"), 4 * MIB, 13)?;
    write_deterministic_file(&p4_cold.join("file_d.bin"), 4 * MIB, 14)?;
    write_deterministic_file(&p4_cold.join("stream.nocache"), 4 * MIB, 15)?;
    write_deterministic_file(&p4_cold.join("save_64k.dat"), 64 * 1024, 16)?;

    fs::write(
        &rules_path,
        r#"
[never_cache]
extensions = ["nocache"]
"#,
    )?;

    println!("=== TideCache Phase 4 SSD Wear & WAF Optimization Verification ===");

    let run_res = (|| -> Result<()> {
        // ============================================================
        // Gate 1: Writeback -> Reconcile Zero False Dehydration
        // ============================================================
        println!("[P4 Gate 1] Testing Writeback timestamp sync (zero false reconcile dehydration)...");
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            let args = vec![
                "--enable-writeback".into(),
                "--debounce-ms".into(),
                "400".into(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            let sync_save = sync_root.join("save_64k.dat");
            let cold_save = p4_cold.join("save_64k.dat");
            let updated_payload = vec![0x5Au8; 64 * 1024];
            fs::write(&sync_save, &updated_payload)?;

            // Wait for debounced writeback to flush & restore InSync
            let mut flushed = false;
            for _ in 0..25 {
                thread::sleep(Duration::from_millis(150));
                if is_placeholder_in_sync(&sync_save).unwrap_or(false)
                    && sha256_file(&cold_save).ok() == sha256_file(&sync_save).ok()
                {
                    flushed = true;
                    break;
                }
            }
            if !flushed {
                bail!("Gate 1 FAILED: dirty file did not flush to HDD in time");
            }

            let phys_before = get_compressed_file_size(&sync_save)?;
            let rec_res = mount.trigger_reconcile()?;
            println!("[P4 Gate 1] Reconcile result: {}", rec_res);
            let updated = parse_kv_u64(&rec_res, "updated").unwrap_or(99);
            let phys_after = get_compressed_file_size(&sync_save)?;
            if updated != 0 || phys_after != phys_before || phys_after == 0 {
                bail!(
                    "Gate 1 FAILED: writeback file was falsely updated/dehydrated! updated={}, phys_before={}, phys_after={}",
                    updated, phys_before, phys_after
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P4 Gate 1] PASS - Writeback preserved LastWriteTime; reconcile updated=0 and hot SSD data retained");

        // ============================================================
        // Gate 2: Adaptive 4K/16K Alignment WAF & NOT_CONTENT_INDEXED
        // ============================================================
        println!("[P4 Gate 2] Testing adaptive 4K/16K alignment WAF & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED...");
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            let sync_nc = sync_root.join("stream.nocache");
            let sync_norm = sync_root.join("file_a.bin");

            // Check FILE_ATTRIBUTE_NOT_CONTENT_INDEXED on placeholder
            let attrs = fs::metadata(&sync_norm)?.file_attributes();
            if (attrs & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0) == 0 {
                bail!(
                    "Gate 2 FAILED: FILE_ATTRIBUTE_NOT_CONTENT_INDEXED not set on placeholder (attrs=0x{:x})",
                    attrs
                );
            }

            let args = vec![
                "--rules-file".into(),
                rules_path.to_string_lossy().to_string(),
                "--random-align-kb".into(),
                "16".into(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            // 8 scattered 4 KiB unbuffered reads (512 KiB apart) on NeverCache -> should transfer ~32 KiB (4K exact align)
            for i in 0..8u64 {
                let off = i * 512 * 1024;
                let got = read_unbuffered_4k(&sync_nc, off)?;
                let exp = read_unbuffered_4k(&p4_cold.join("stream.nocache"), off)?;
                if got != exp {
                    bail!("Gate 2 FAILED: NeverCache 4K read mismatch at {}", off);
                }
            }
            let snap_nc = mount.trigger_evict()?;
            let tbw_nc = parse_kv_u64(&snap_nc, "tbw_written").unwrap_or(u64::MAX);

            // 8 scattered 4 KiB unbuffered reads (512 KiB apart) on Normal (16 KiB align) -> should transfer ~128 KiB (vs 512 KiB before!)
            for i in 0..8u64 {
                let off = i * 512 * 1024;
                let got = read_unbuffered_4k(&sync_norm, off)?;
                let exp = read_unbuffered_4k(&p4_cold.join("file_a.bin"), off)?;
                if got != exp {
                    bail!("Gate 2 FAILED: Normal 4K read mismatch at {}", off);
                }
            }
            let snap_norm = mount.trigger_evict()?;
            let tbw_total = parse_kv_u64(&snap_norm, "tbw_written").unwrap_or(u64::MAX);
            let tbw_norm = tbw_total.saturating_sub(tbw_nc);
            println!(
                "[P4 Gate 2] 8x4K random reads actual CfExecute SSD transfer: NeverCache={} KiB (WAF {:.2}x), Normal(16K align)={} KiB (WAF {:.2}x) | old 64K align would be 512 KiB each",
                tbw_nc / 1024,
                tbw_nc as f64 / (32.0 * 1024.0),
                tbw_norm / 1024,
                tbw_norm as f64 / (32.0 * 1024.0),
            );
            if tbw_nc > 64 * 1024 || tbw_norm > 192 * 1024 {
                bail!(
                    "Gate 2 FAILED: transfer WAF too high! tbw_nc={} B (expected <=64 KiB), tbw_norm={} B (expected <=192 KiB)",
                    tbw_nc, tbw_norm
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P4 Gate 2] PASS - NeverCache 4K exact align, Normal 16K align (vs 64K before), NOT_CONTENT_INDEXED set");

        // ============================================================
        // Gate 3: Proactive NeverCache Idle Dehydration + 1 GiB Region Partial Dehydration
        // ============================================================
        println!("[P4 Gate 3] Testing proactive NeverCache idle dehydration & 1 GiB partial region dehydration...");
        // 3A: NeverCache proactive idle reclamation with max_cache_mb = 0
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            let args = vec![
                "--max-cache-mb".into(),
                "0".into(),
                "--never-cache-idle-secs".into(),
                "2".into(),
                "--rules-file".into(),
                rules_path.to_string_lossy().to_string(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            let sync_nc = sync_root.join("stream.nocache");
            let _ = sha256_file(&sync_nc)?;
            let phys_before = get_compressed_file_size(&sync_nc)?;
            if phys_before == 0 {
                bail!("Gate 3A FAILED: stream.nocache was not hydrated");
            }
            thread::sleep(Duration::from_millis(2300));
            let res = mount.trigger_evict()?;
            println!("[P4 Gate 3A] NeverCache idle evict: {}", res);
            let phys_after = get_compressed_file_size(&sync_nc)?;
            let nc_evicted = parse_kv_u64(&res, "nc_idle_evicted").unwrap_or(0);
            if nc_evicted < 1 || phys_after != 0 {
                bail!(
                    "Gate 3A FAILED: NeverCache did not proactively dehydrate (nc_idle_evicted={}, phys_after={})",
                    nc_evicted, phys_after
                );
            }
            mount.stop_gracefully()?;
        }

        // 3B: 1 GiB file region-level partial dehydration (keep Hot Region 1, evict Cold Region 4)
        prepare_sync_root(&cold_store, &sync_root)?;
        {
            let args = vec![
                "--max-cache-mb".into(),
                "12".into(),
                "--high-watermark".into(),
                "60".into(), // 7.2 MiB
                "--low-watermark".into(),
                "45".into(), // 5.4 MiB
                "--min-residency-secs".into(),
                "0".into(),
                "--freq-cooldown-ms".into(),
                "300".into(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &cold_store,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            let sync_big = sync_root.join(&big_rel);
            let exp_hot = sha256_range(&cold_big, 16 * MIB, 2 * MIB)?;

            // Region 1 (offset 16 MiB): access twice across cooldown -> Main (HOT)
            let _ = sha256_range(&sync_big, 16 * MIB, 2 * MIB)?;
            thread::sleep(Duration::from_millis(450));
            let _ = sha256_range(&sync_big, 18 * MIB, 2 * MIB)?;

            // Region 4 (offset 64 MiB): single one-hit read -> Small (COLD)
            let _ = sha256_range(&sync_big, 64 * MIB, 4 * MIB)?;

            let phys_before = get_compressed_file_size(&sync_big)?;
            let res = mount.trigger_evict()?;
            let phys_after = get_compressed_file_size(&sync_big)?;
            println!(
                "[P4 Gate 3B] 1 GiB partial region evict: before={:.2} MiB -> after={:.2} MiB | {}",
                phys_before as f64 / MIB as f64,
                phys_after as f64 / MIB as f64,
                res
            );
            let reg_evicted = parse_kv_u64(&res, "region_evicted").unwrap_or(0);
            if phys_before > 12 * MIB {
                bail!(
                    "Gate 3B FAILED: read-ahead feedback amplification regressed! before={} B (expected <=12 MiB)",
                    phys_before
                );
            }
            if reg_evicted < 1 || phys_after == 0 || phys_after >= phys_before {
                bail!(
                    "Gate 3B FAILED: expected partial region eviction (region_evicted>=1, 0 < after < before), got reg={}, before={}, after={}",
                    reg_evicted, phys_before, phys_after
                );
            }
            mount.stop_gracefully()?;

            // Offline read of Hot Region 1 (16 MiB..18 MiB) with provider STOPPED!
            // Proves Region 1 remained physically intact on SSD while Region 4 was dehydrated.
            let got_hot_offline = sha256_range(&sync_big, 16 * MIB, 2 * MIB)?;
            if got_hot_offline != exp_hot {
                bail!("Gate 3B FAILED: offline hot region SHA-256 mismatch!");
            }
        }
        println!("[P4 Gate 3] PASS - NeverCache proactively reclaimed & 1 GiB cold region evicted while hot region stayed offline-readable");

        // ============================================================
        // Gate 4: S3-FIFO Ghost Queue Promotion + HDD Heat Persistence Across Restart
        // ============================================================
        println!("[P4 Gate 4] Testing S3-FIFO Ghost promotion & HDD heat persistence across restart...");
        let _ = fs::remove_file(&heat_state);
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            let args = vec![
                "--max-cache-mb".into(),
                "10".into(),
                "--high-watermark".into(),
                "80".into(), // 8 MiB
                "--low-watermark".into(),
                "50".into(), // 5 MiB
                "--min-residency-secs".into(),
                "0".into(),
                "--freq-cooldown-ms".into(),
                "400".into(),
                "--heat-state-file".into(),
                heat_state.to_string_lossy().to_string(),
            ];
            let mount1 = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            // Hydrate a, b, c (all Small, 12 MiB >= 8 MiB) with wide spacing so
            // worker concurrency cannot invert their Small-queue last_access order.
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;
            thread::sleep(Duration::from_millis(200));
            let _ = sha256_file(&sync_root.join("file_b.bin"))?;
            thread::sleep(Duration::from_millis(200));
            let _ = sha256_file(&sync_root.join("file_c.bin"))?;

            // Evict: file_a and file_b evicted into Ghost; file_c stays
            let _ = mount1.trigger_evict()?;
            if get_compressed_file_size(&sync_root.join("file_a.bin"))? != 0 {
                bail!("Gate 4 FAILED: file_a should have been evicted into Ghost");
            }

            // Re-read file_a ONCE -> Ghost hit promotes file_a directly to Main!
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;
            let snap = mount1.trigger_evict()?;
            let ghost_hits = parse_kv_u64(&snap, "ghost_hits").unwrap_or(0);
            println!("[P4 Gate 4] After Ghost re-hit: ghost_hits={} | {}", ghost_hits, snap);
            if ghost_hits < 1 {
                bail!("Gate 4 FAILED: expected ghost_hits >= 1, got {}", snap);
            }
            mount1.stop_gracefully()?;

            if !heat_state.exists() {
                bail!("Gate 4 FAILED: heat state file was not persisted to HDD");
            }
            let persisted = fs::read_to_string(&heat_state)?;
            let file_a_is_main = persisted.lines().any(|line| {
                let parts: Vec<&str> = line.splitn(7, '|').collect();
                parts.len() == 7
                    && parts[0] == "E"
                    && parts[1] == "M"
                    && parts[6].eq_ignore_ascii_case("file_a.bin")
            });
            if !file_a_is_main {
                bail!(
                    "Gate 4 FAILED: persisted heat_state does not record file_a.bin as Main:\n{}",
                    persisted
                );
            }

            // Restart Mount #2 loading heat_state -> file_a must remain Main!
            let mount2 = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            // Hydrate file_d (Small). Now SSD has file_a (Main), file_c (Small), file_d (Small) = 12 MiB
            let _ = sha256_file(&sync_root.join("file_d.bin"))?;
            let res2 = mount2.trigger_evict()?;
            println!("[P4 Gate 4] Post-restart evict: {}", res2);
            let phys_a = get_compressed_file_size(&sync_root.join("file_a.bin"))?;
            if phys_a == 0 {
                bail!("Gate 4 FAILED: Ghost-promoted Main file_a was evicted after restart!");
            }
            mount2.stop_gracefully()?;
        }
        println!("[P4 Gate 4] PASS - Ghost promoted re-accessed file to Main & heat persisted cleanly across restart");

        // ============================================================
        // Gate 5: Tiered TBW Protection (70% Soft / 100% Hard Eviction Freeze)
        // ============================================================
        println!("[P4 Gate 5] Testing tiered TBW (70% Soft / 100% Hard routine eviction freeze)...");
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            // max=16 MiB, high=70% (11.2 MiB), emergency=95% (15.2 MiB), daily TBW=10 MiB (soft=7 MiB, hard=10 MiB)
            let args = vec![
                "--max-cache-mb".into(),
                "16".into(),
                "--high-watermark".into(),
                "70".into(),
                "--low-watermark".into(),
                "50".into(),
                "--min-residency-secs".into(),
                "0".into(),
                "--daily-tbw-budget-mb".into(),
                "10".into(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            // Hydrate 8 MiB (file_a + file_b) -> crosses 70% Soft (7 MiB)
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;
            let _ = sha256_file(&sync_root.join("file_b.bin"))?;
            let res_soft = mount.trigger_evict()?;
            let lvl_soft = parse_kv_str(&res_soft, "tbw_level").unwrap_or("");
            println!("[P4 Gate 5] At 8 MiB / 10 MiB budget: tbw_level={}", lvl_soft);
            if lvl_soft != "soft" {
                bail!("Gate 5 FAILED: expected tbw_level=soft, got {}", res_soft);
            }

            // Hydrate 4 MiB more (file_c) -> 12 MiB total: crosses 100% Hard (10 MiB) AND high watermark (11.2 MiB),
            // but stays below emergency watermark (15.2 MiB) -> routine eviction MUST be frozen!
            let _ = sha256_file(&sync_root.join("file_c.bin"))?;
            let res_hard = mount.trigger_evict()?;
            let lvl_hard = parse_kv_str(&res_hard, "tbw_level").unwrap_or("");
            let evicted_hard = parse_kv_u64(&res_hard, "evicted").unwrap_or(99);
            let frozen_hard = parse_kv_u64(&res_hard, "tbw_frozen").unwrap_or(0);
            println!("[P4 Gate 5] At 12 MiB / 10 MiB budget: {}", res_hard);
            if lvl_hard != "hard" || evicted_hard != 0 || frozen_hard < 1 {
                bail!(
                    "Gate 5 FAILED: expected tbw_level=hard, evicted=0, tbw_frozen>=1, got {}",
                    res_hard
                );
            }

            // Verify Hard TBW drops Normal file alignment from 16 KiB to 4 KiB.
            // Wait for any trailing read-ahead from file_c.bin to settle (two identical
            // global tbw_written snapshots) before measuring the 4x4K delta.
            let mut tbw_before_4k = parse_kv_u64(&res_hard, "tbw_written").unwrap_or(0);
            for _ in 0..5 {
                thread::sleep(Duration::from_millis(200));
                let quiet_snap = mount.trigger_evict()?;
                let cur = parse_kv_u64(&quiet_snap, "tbw_written").unwrap_or(0);
                if cur == tbw_before_4k {
                    break;
                }
                tbw_before_4k = cur;
            }
            let sync_d = sync_root.join("file_d.bin");
            for i in 0..4u64 {
                let off = i * 512 * 1024;
                let got = read_unbuffered_4k(&sync_d, off)?;
                let exp = read_unbuffered_4k(&p4_cold.join("file_d.bin"), off)?;
                if got != exp {
                    bail!("Gate 5 FAILED: Hard-mode 4K read mismatch at {}", off);
                }
            }
            let res_after_4k = mount.trigger_evict()?;
            let tbw_after_4k = parse_kv_u64(&res_after_4k, "tbw_written").unwrap_or(0);
            let delta_4k = tbw_after_4k.saturating_sub(tbw_before_4k);
            println!(
                "[P4 Gate 5] Hard-mode 4x4K random reads on Normal file: delta={} KiB (expected <=32 KiB, vs 64 KiB at 16K align)",
                delta_4k / 1024
            );
            if delta_4k > 32 * 1024 {
                bail!(
                    "Gate 5 FAILED: Hard TBW did not downgrade Normal alignment to 4 KiB (delta={} B)",
                    delta_4k
                );
            }

            // Hydrate rest of file_d.bin -> 16 MiB / 16 MiB (100% >= 95% emergency watermark)
            // Emergency watermark MUST unfreeze eviction even while TBW Hard is active!
            let _ = sha256_file(&sync_d)?;
            let res_emerg = mount.trigger_evict()?;
            let evicted_emerg = parse_kv_u64(&res_emerg, "evicted").unwrap_or(0);
            let before_emerg = parse_kv_u64(&res_emerg, "before").unwrap_or(0);
            let after_emerg = parse_kv_u64(&res_emerg, "after").unwrap_or(u64::MAX);
            println!("[P4 Gate 5] Emergency watermark (>=95%) evict: {}", res_emerg);
            if evicted_emerg < 1 || after_emerg >= before_emerg {
                bail!(
                    "Gate 5 FAILED: emergency watermark did not unfreeze Hard-mode eviction (evicted={}, before={}, after={})",
                    evicted_emerg, before_emerg, after_emerg
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P4 Gate 5] PASS - Tiered TBW Hard freeze, 4K align downgrade, and emergency (>=95%) unfreeze verified");

        // ============================================================
        // Gate 6: Soft TBW Doubles min_residency_secs (2s -> 4s)
        // ============================================================
        println!("[P4 Gate 6] Testing Soft TBW min_residency_secs doubling (2s -> 4s)...");
        prepare_sync_root(&p4_cold, &sync_root)?;
        {
            // max=10 MiB, high=70% (7 MiB), low=40% (4 MiB), min_res=2s, daily_tbw=10 MiB (soft=7 MiB, hard=10 MiB)
            let args = vec![
                "--max-cache-mb".into(),
                "10".into(),
                "--high-watermark".into(),
                "70".into(),
                "--low-watermark".into(),
                "40".into(),
                "--min-residency-secs".into(),
                "2".into(),
                "--daily-tbw-budget-mb".into(),
                "10".into(),
            ];
            let mount = P4Mount::spawn(
                &exe,
                &p4_cold,
                &sync_root,
                stop_file.clone(),
                evict_trig.clone(),
                rec_trig.clone(),
                &args,
            )?;

            // Hydrate 8 MiB (file_a + file_b) -> crosses 70% Soft (7 MiB) while staying below Hard (10 MiB)
            let _ = sha256_file(&sync_root.join("file_a.bin"))?;
            let _ = sha256_file(&sync_root.join("file_b.bin"))?;

            // Wait 2.4s: past normal min_residency (2s), but BELOW doubled Soft residency (4s)
            thread::sleep(Duration::from_millis(2400));
            let res_early = mount.trigger_evict()?;
            println!("[P4 Gate 6] At 2.4s (normal=2s, soft=4s): {}", res_early);
            let lvl_early = parse_kv_str(&res_early, "tbw_level").unwrap_or("");
            let evicted_early = parse_kv_u64(&res_early, "evicted").unwrap_or(99);
            let residency_early = parse_kv_u64(&res_early, "residency").unwrap_or(0);
            if lvl_early != "soft" || evicted_early != 0 || residency_early < 1 {
                bail!(
                    "Gate 6 FAILED: expected Soft TBW to protect files at 2.4s (level=soft, evicted=0, residency>=1), got {}",
                    res_early
                );
            }

            // Wait 2.0s more (total ~4.4s > 4s doubled residency) -> eviction MUST now proceed
            thread::sleep(Duration::from_millis(2000));
            let res_late = mount.trigger_evict()?;
            println!("[P4 Gate 6] At 4.4s (> soft=4s): {}", res_late);
            let evicted_late = parse_kv_u64(&res_late, "evicted").unwrap_or(0);
            if evicted_late < 1 {
                bail!(
                    "Gate 6 FAILED: expected eviction to proceed past doubled 4s Soft residency, got {}",
                    res_late
                );
            }
            mount.stop_gracefully()?;
        }
        println!("[P4 Gate 6] PASS - Soft TBW doubled min_residency_secs (2s -> 4s) verified");

        Ok(())
    })();

    // Clean up temporary Phase 4 fixtures (preserving world_1024mb.pak!)
    let _ = unregister_sync_root(&sync_root);
    if sync_root.exists() {
        let _ = fs::remove_dir_all(&sync_root);
    }
    if p4_cold.exists() {
        let _ = fs::remove_dir_all(&p4_cold);
    }
    let _ = fs::remove_file(&rules_path);
    let _ = fs::remove_file(&stop_file);
    let _ = fs::remove_file(&evict_trig);
    let _ = fs::remove_file(evict_trig.with_extension("done"));
    let _ = fs::remove_file(&rec_trig);
    let _ = fs::remove_file(rec_trig.with_extension("done"));

    run_res?;
    println!("=== ALL 6 PHASE-4 GATES PASSED ===");
    Ok(())
}
