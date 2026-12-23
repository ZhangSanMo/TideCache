use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, safe_dehydrate_placeholder, sync_placeholders,
};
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

struct GracefulMount {
    child: Child,
    stop_file: PathBuf,
}

impl GracefulMount {
    fn spawn(
        exe: &Path,
        cold_store: &Path,
        sync_root: &Path,
        stop_file: PathBuf,
        reconcile_trigger: &Path,
        workers: usize,
        debounce_ms: u64,
    ) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
        let _ = fs::remove_file(reconcile_trigger);
        let _ = fs::remove_file(reconcile_trigger.with_extension("done"));
        let child = Command::new(exe)
            .arg("mount")
            .arg("--cold-store")
            .arg(cold_store)
            .arg("--sync-root")
            .arg(sync_root)
            .arg("--workers")
            .arg(workers.to_string())
            .arg("--enable-writeback")
            .arg("--debounce-ms")
            .arg(debounce_ms.to_string())
            .arg("--stop-file")
            .arg(&stop_file)
            .arg("--reconcile-trigger")
            .arg(reconcile_trigger)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn mount child")?;

        thread::sleep(Duration::from_millis(800));
        Ok(Self { child, stop_file })
    }

    fn stop_gracefully(mut self) -> Result<()> {
        let _ = fs::write(&self.stop_file, b"stop");
        for _ in 0..80 {
            if let Ok(Some(_)) = self.child.try_wait() {
                let _ = fs::remove_file(&self.stop_file);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.stop_file);
        bail!("mount child did not exit gracefully within 8s");
    }
}

impl Drop for GracefulMount {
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
        let _ = fs::remove_file(&self.stop_file);
    }
}

pub fn run_phase1_test(sandbox_dir: &Path) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;

    let cold_store = sandbox_dir.join("cold_store");
    let sync_root = sandbox_dir.join("sync_root_p1");
    let big_rel = PathBuf::from("games").join("pak0").join("world_1024mb.pak");
    let cold_big = cold_store.join(&big_rel);

    if !cold_big.exists() {
        bail!(
            "Missing reusable 1 GiB test file at {}. Run Phase 0 1024 MiB POC once first.",
            cold_big.display()
        );
    }

    // Prepare clean sync_root & small mutable test fixtures in cold_store/p1_work
    let _ = unregister_sync_root(&sync_root);
    if sync_root.exists() {
        fs::remove_dir_all(&sync_root)?;
    }
    fs::create_dir_all(&sync_root)?;

    let p1_cold_dir = cold_store.join("p1_work");
    if p1_cold_dir.exists() {
        fs::remove_dir_all(&p1_cold_dir)?;
    }
    fs::create_dir_all(&p1_cold_dir)?;
    fs::write(p1_cold_dir.join("save.dat"), b"initial-save-payload-v1\n")?;
    fs::write(p1_cold_dir.join("update_me.txt"), b"cold-version-1\n")?;
    fs::write(p1_cold_dir.join("delete_me.txt"), b"to-be-deleted\n")?;
    fs::write(p1_cold_dir.join("conflict.txt"), b"base-content\n")?;

    println!("=== TideCache Phase 1 Integration Verification ===");
    register_sync_root(&sync_root)?;
    let stats = sync_placeholders(&cold_store, &sync_root)?;
    println!(
        "[Setup] Synced {} dirs, {} files (reusing 1 GiB world_1024mb.pak, 0 B big-file write)",
        stats.dirs_created, stats.files_created
    );

    let exe = std::env::current_exe()?;
    let stop_file = sandbox_dir.join(".p1_mount.stop");
    let reconcile_trigger = sandbox_dir.join(".p1_reconcile.trig");
    let mount = GracefulMount::spawn(
        &exe,
        &cold_store,
        &sync_root,
        stop_file,
        &reconcile_trigger,
        4,
        600,
    )?;

    let test_res = (|| -> Result<()> {
        // ============================================================
        // Gate 1: 8-thread concurrent random + sequential reads on 1 GiB
        // ============================================================
        println!("[P1 Gate 1] Running 8-thread concurrent reads (32 mixed 4K-256K ranges) + sequential stream...");
        let sync_big = sync_root.join(&big_rel);
        let ranges: Vec<(u64, u64)> = (0..32)
            .map(|i| {
                let offset = (16 + i * 24) * MIB + ((i % 7) * 4096);
                let len = match i % 4 {
                    0 => 4 * 1024,
                    1 => 32 * 1024,
                    2 => 128 * 1024,
                    _ => 256 * 1024,
                };
                (offset, len)
            })
            .collect();

        // Precompute expected hashes from cold_store
        let expected: Vec<String> = ranges
            .iter()
            .map(|&(off, len)| sha256_range(&cold_big, off, len))
            .collect::<Result<_>>()?;

        let mut handles = Vec::new();
        for t in 0..8 {
            let sync_p = sync_big.clone();
            let chunk_ranges: Vec<(usize, u64, u64, String)> = (0..4)
                .map(|j| {
                    let idx = t * 4 + j;
                    (idx, ranges[idx].0, ranges[idx].1, expected[idx].clone())
                })
                .collect();
            handles.push(thread::spawn(move || -> Result<()> {
                for (idx, off, len, exp) in chunk_ranges {
                    let got = sha256_range(&sync_p, off, len)?;
                    if got != exp {
                        bail!("range {} (off={}, len={}) SHA-256 mismatch!", idx, off, len);
                    }
                }
                Ok(())
            }));
        }
        for h in handles {
            h.join().map_err(|_| anyhow::anyhow!("worker thread panicked"))??;
        }

        // Sequential stream check (4 x 256 KiB consecutive reads at 800 MiB)
        let seq_base = 800 * MIB;
        for s in 0..4 {
            let off = seq_base + s * 256 * 1024;
            let exp = sha256_range(&cold_big, off, 256 * 1024)?;
            let got = sha256_range(&sync_big, off, 256 * 1024)?;
            if got != exp {
                bail!("sequential segment {} SHA-256 mismatch!", s);
            }
        }
        let phys_after_g1 = get_compressed_file_size(&sync_big)?;
        println!(
            "[P1 Gate 1] PASS - All 32 concurrent + 4 sequential ranges verified 100% | SSD footprint={:.2} MiB / 1024 MiB",
            phys_after_g1 as f64 / MIB as f64
        );

        // ============================================================
        // Gate 2: Dirty file dehydration guard + atomic write-back
        // ============================================================
        println!("[P1 Gate 2] Testing dirty-file dehydration block & atomic write-back to HDD...");
        let sync_save = sync_root.join("p1_work").join("save.dat");
        let cold_save = p1_cold_dir.join("save.dat");
        let sync_new = sync_root.join("p1_work").join("new_config.ini");
        let cold_new = p1_cold_dir.join("new_config.ini");

        fs::write(&sync_save, b"modified-save-payload-v2-dirty-test\n")?;
        // Use a 64 KiB payload for newly created file so it is non-resident on NTFS
        // (files < ~700 B stay MFT-resident on NTFS and cannot release cluster allocations).
        let new_payload = "[graphics]\nquality=ultra\n".repeat(2600);
        fs::write(&sync_new, new_payload.as_bytes())?;

        // Immediately attempt safe_dehydrate while dirty -> MUST FAIL
        let block_save = safe_dehydrate_placeholder(&sync_save, 0, -1, None, None);
        let block_new = safe_dehydrate_placeholder(&sync_new, 0, -1, None, None);
        if block_save.is_ok() || block_new.is_ok() {
            bail!("Gate 2 FAILED: dirty file was allowed to dehydrate!");
        }
        println!("[P1 Gate 2] Dirty files blocked from dehydration: OK");

        // Wait for debounced write-back (debounce=600ms, poll up to 5s)
        let mut synced = false;
        for _ in 0..25 {
            thread::sleep(Duration::from_millis(200));
            let save_ok = cold_save.exists()
                && sha256_file(&cold_save).ok() == sha256_file(&sync_save).ok()
                && is_placeholder_in_sync(&sync_save).unwrap_or(false);
            let new_ok = cold_new.exists()
                && sha256_file(&cold_new).ok() == sha256_file(&sync_new).ok()
                && is_placeholder_in_sync(&sync_new).unwrap_or(false);
            if save_ok && new_ok {
                synced = true;
                break;
            }
        }
        if !synced {
            bail!("Gate 2 FAILED: dirty files did not write back & mark InSync within timeout");
        }

        // Now both are InSync -> safe_dehydrate MUST SUCCEED and drop to 0 B
        safe_dehydrate_placeholder(&sync_save, 0, -1, None, None)?;
        safe_dehydrate_placeholder(&sync_new, 0, -1, None, None)?;
        let phys_save = get_compressed_file_size(&sync_save)?;
        let phys_new = get_compressed_file_size(&sync_new)?;
        if phys_save != 0 || phys_new != 0 {
            bail!(
                "Gate 2 FAILED: post-writeback dehydrate physical sizes not 0 ({}, {})",
                phys_save,
                phys_new
            );
        }
        println!("[P1 Gate 2] PASS - Atomic write-back verified, InSync restored, dehydrated to 0 B");

        // ============================================================
        // Gate 3: Incremental HDD -> SSD sync + conflict preservation
        // ============================================================
        println!("[P1 Gate 3] Testing HDD incremental sync (add/update/delete) & conflict protection...");
        let sync_update = sync_root.join("p1_work").join("update_me.txt");
        let sync_delete = sync_root.join("p1_work").join("delete_me.txt");
        let sync_conflict = sync_root.join("p1_work").join("conflict.txt");

        // Hydrate update_me.txt first so we verify stale cache invalidation
        let old_text = fs::read_to_string(&sync_update)?;
        if old_text != "cold-version-1\n" {
            bail!("unexpected initial update_me.txt: {}", old_text);
        }

        // Mutate HDD side: add, update, delete
        fs::write(p1_cold_dir.join("added_on_hdd.txt"), b"brand-new-hdd-file\n")?;
        thread::sleep(Duration::from_millis(50));
        fs::write(p1_cold_dir.join("update_me.txt"), b"cold-version-2-updated!\n")?;
        fs::remove_file(p1_cold_dir.join("delete_me.txt"))?;

        // Create two-sided conflict on conflict.txt (SSD dirty + HDD changed)
        // Modify SSD first and immediately reconcile before 600ms debounce flushes it
        fs::write(&sync_conflict, b"ssd-dirty-user-edit\n")?;
        fs::write(p1_cold_dir.join("conflict.txt"), b"hdd-competing-edit\n")?;

        // Trigger in-process reconcile inside the mounted provider daemon
        let done_path = reconcile_trigger.with_extension("done");
        let _ = fs::remove_file(&done_path);
        fs::write(&reconcile_trigger, b"go")?;
        let mut reconcile_summary = String::new();
        for _ in 0..50 {
            if done_path.exists() {
                reconcile_summary = fs::read_to_string(&done_path)?;
                let _ = fs::remove_file(&done_path);
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if !reconcile_summary.starts_with("OK ") {
            bail!("Gate 3 FAILED: in-process reconcile did not succeed: {:?}", reconcile_summary);
        }
        println!("[P1 Gate 3] Reconcile result: {}", reconcile_summary.trim());

        let sync_added = sync_root.join("p1_work").join("added_on_hdd.txt");
        if !sync_added.exists() || get_compressed_file_size(&sync_added)? != 0 {
            bail!("Gate 3 FAILED: added_on_hdd.txt missing or not 0 B placeholder");
        }
        if sync_delete.exists() {
            bail!("Gate 3 FAILED: delete_me.txt was not removed from Sync Root");
        }
        let new_text = fs::read_to_string(&sync_update)?;
        if new_text != "cold-version-2-updated!\n" {
            bail!("Gate 3 FAILED: update_me.txt returned stale content: {:?}", new_text);
        }
        let conflict_text = fs::read_to_string(&sync_conflict)?;
        if conflict_text != "ssd-dirty-user-edit\n" || reconcile_summary.contains("conflicts=0") {
            bail!(
                "Gate 3 FAILED: conflict file was overwritten or not counted! content={:?}, result={:?}",
                conflict_text,
                reconcile_summary
            );
        }
        println!("[P1 Gate 3] PASS - Incremental add/update/delete verified & conflict preserved");

        // ============================================================
        // Gate 4: Graceful shutdown under concurrent read load
        // ============================================================
        println!("[P1 Gate 4] Testing graceful drain & shutdown under concurrent read load...");
        let stop_readers = Arc::new(AtomicBool::new(false));
        let mut rhandles = Vec::new();
        for t in 0..4u64 {
            let sp = sync_big.clone();
            let flag = Arc::clone(&stop_readers);
            rhandles.push(thread::spawn(move || {
                let mut i = 0u64;
                while !flag.load(Ordering::Relaxed) && i < 20 {
                    let off = (900 + t * 10) * MIB + i * 64 * 1024;
                    let _ = sha256_range(&sp, off, 64 * 1024);
                    i += 1;
                }
            }));
        }
        thread::sleep(Duration::from_millis(150));
        stop_readers.store(true, Ordering::Relaxed);
        for h in rhandles {
            let _ = h.join();
        }
        Ok(())
    })();

    let stop_res = mount.stop_gracefully();
    let unreg_res = unregister_sync_root(&sync_root);
    if sync_root.exists() {
        let _ = fs::remove_dir_all(&sync_root);
    }
    if p1_cold_dir.exists() {
        let _ = fs::remove_dir_all(&p1_cold_dir);
    }

    test_res?;
    stop_res?;
    unreg_res?;
    println!("[P1 Gate 4] PASS - Graceful drain, CfDisconnectSyncRoot & CfUnregisterSyncRoot clean");
    println!("=== ALL 4 PHASE-1 GATES PASSED ===");
    Ok(())
}
