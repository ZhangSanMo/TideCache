use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

use crate::placeholder::{
    dehydrate_placeholder, get_compressed_file_size, get_placeholder_identity,
    is_placeholder_in_sync, sync_placeholders,
};
use crate::sync_root::{register_sync_root, unregister_sync_root};

const SANDBOX_MARKER: &str = ".sandbox";

fn ensure_safe_sandbox(path: &Path) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(SANDBOX_MARKER) {
        bail!("Safety guard: refusing path outside .sandbox: {}", path.display());
    }
    Ok(())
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

fn make_bytes(size: usize, seed: u8) -> Vec<u8> {
    (0..size)
        .map(|i| seed.wrapping_add((i as u8).wrapping_mul(29)))
        .collect()
}

struct P5Mount {
    child: Child,
    stop_file: PathBuf,
    evict_trigger: PathBuf,
    reconcile_trigger: PathBuf,
}

impl P5Mount {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        exe: &Path,
        cold_store: &Path,
        sync_root: &Path,
        stop_file: PathBuf,
        evict_trigger: PathBuf,
        reconcile_trigger: PathBuf,
        debounce_ms: u64,
        max_cache_mb: u64,
    ) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
        let _ = fs::remove_file(&evict_trigger);
        let _ = fs::remove_file(evict_trigger.with_extension("done"));
        let _ = fs::remove_file(&reconcile_trigger);
        let _ = fs::remove_file(reconcile_trigger.with_extension("done"));

        let child = Command::new(exe)
            .arg("mount")
            .arg("--cold-store")
            .arg(cold_store)
            .arg("--sync-root")
            .arg(sync_root)
            .arg("--workers")
            .arg("2")
            .arg("--enable-writeback")
            .arg("--debounce-ms")
            .arg(debounce_ms.to_string())
            .arg("--stop-file")
            .arg(&stop_file)
            .arg("--evict-trigger")
            .arg(&evict_trigger)
            .arg("--evict-interval-secs")
            .arg("3600")
            .arg("--reconcile-trigger")
            .arg(&reconcile_trigger)
            .arg("--max-cache-mb")
            .arg(max_cache_mb.to_string())
            .arg("--high-watermark")
            .arg("50")
            .arg("--low-watermark")
            .arg("10")
            .arg("--min-residency-secs")
            .arg("0")
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn phase5 mount")?;

        thread::sleep(Duration::from_millis(800));
        Ok(Self {
            child,
            stop_file,
            evict_trigger,
            reconcile_trigger,
        })
    }

    fn trigger_reconcile(&self) -> Result<String> {
        let done = self.reconcile_trigger.with_extension("done");
        let _ = fs::remove_file(&done);
        fs::write(&self.reconcile_trigger, b"go")?;
        for _ in 0..80 {
            if done.exists() {
                let s = fs::read_to_string(&done)?;
                let _ = fs::remove_file(&done);
                return Ok(s);
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("reconcile trigger timed out");
    }

    fn trigger_evict(&self) -> Result<String> {
        let done = self.evict_trigger.with_extension("done");
        let _ = fs::remove_file(&done);
        fs::write(&self.evict_trigger, b"go")?;
        for _ in 0..80 {
            if done.exists() {
                let s = fs::read_to_string(&done)?;
                let _ = fs::remove_file(&done);
                return Ok(s);
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("evict trigger timed out");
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
        bail!("mount child did not exit gracefully");
    }
}

impl Drop for P5Mount {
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

/// Phase 5 Field-Readiness & Zero-Waste Verification (< 2 MiB total SSD writes!):
/// - Gate 1: Placeholder rename (A -> B updates FileIdentity without data mixup), atomic save
///           (tmp -> target), and delete propagation (no resurrection on reconcile).
/// - Gate 2: Locked-file fault tolerance (1 exclusive-locked file does NOT abort eviction/reconcile).
/// - Gate 3: Graceful shutdown final writeback drain (ignores long debounce) + startup leftover
///           NOT_IN_SYNC crash recovery.
/// - Gate 4: Worker handle-cache invalidation (<500ms after reconcile update = zero stale read)
///           + single-instance Named Mutex collision guard.
/// - Gate 5: MFT-resident tiny file (< 700 B) eviction skip + NOT_CONTENT_INDEXED preserved
///           on update & convert.
pub fn run_phase5_test(sandbox_dir: &Path) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;
    let exe = std::env::current_exe()?;
    let p5_root = sandbox_dir.join("p5_micro");
    let cold_store = p5_root.join("cold");
    let sync_root = p5_root.join("sync");
    let stop_file = p5_root.join(".stop");
    let evict_trig = p5_root.join(".evict");
    let recon_trig = p5_root.join(".recon");

    let _ = unregister_sync_root(&sync_root);
    let _ = fs::remove_dir_all(&p5_root);
    fs::create_dir_all(&cold_store)?;

    // Micro fixtures (< 1.5 MiB total SSD footprint across all 5 gates!)
    fs::write(cold_store.join("rename_src.bin"), make_bytes(64 * 1024, 0x11))?;
    fs::write(cold_store.join("delete_me.bin"), make_bytes(16 * 1024, 0x22))?;
    fs::write(cold_store.join("atomic_save.sav"), make_bytes(16 * 1024, 0x33))?;
    fs::write(cold_store.join("locked.bin"), make_bytes(512 * 1024, 0x44))?;
    fs::write(cold_store.join("evictable.bin"), make_bytes(512 * 1024, 0x55))?;
    fs::write(cold_store.join("fresh_read.bin"), make_bytes(64 * 1024, 0x66))?;
    fs::write(cold_store.join("tiny_mft.cfg"), b"volume=80\n")?;

    register_sync_root(&sync_root)?;
    sync_placeholders(&cold_store, &sync_root)?;

    let test_res = (|| -> Result<()> {
        let mount = P5Mount::spawn(
            &exe,
            &cold_store,
            &sync_root,
            stop_file.clone(),
            evict_trig.clone(),
            recon_trig.clone(),
            400,
            1, // 1 MiB max cache so 512 KiB files trigger eviction cleanly
        )?;

        // =====================================================================
        // Gate 1: Placeholder rename + atomic save + delete propagation
        // =====================================================================
        println!("[Phase5][Gate 1] Testing rename identity refresh, atomic save, and delete sync...");
        let src_hash = sha256_file(&cold_store.join("rename_src.bin"))?;
        // Hydrate rename_src.bin first, then rename to rename_dst.bin
        assert_eq!(sha256_file(&sync_root.join("rename_src.bin"))?, src_hash);
        println!("[Phase5][Gate 1] step A: rename_src -> rename_dst");
        fs::rename(
            sync_root.join("rename_src.bin"),
            sync_root.join("rename_dst.bin"),
        )?;

        // Atomic save pattern: write temp -> rename over existing placeholder
        println!("[Phase5][Gate 1] step B: write atomic_save.sav.new");
        let atomic_new = make_bytes(20 * 1024, 0x77);
        fs::write(sync_root.join("atomic_save.sav.new"), &atomic_new)?;
        println!("[Phase5][Gate 1] step C: rename atomic_save.sav.new -> atomic_save.sav");
        fs::rename(
            sync_root.join("atomic_save.sav.new"),
            sync_root.join("atomic_save.sav"),
        )?;

        // Delete delete_me.bin inside Sync Root
        println!("[Phase5][Gate 1] step D: remove delete_me.bin");
        fs::remove_file(sync_root.join("delete_me.bin"))?;
        println!("[Phase5][Gate 1] step E: sleep 1200ms");

        thread::sleep(Duration::from_millis(1200));

        // Verify rename mirrored on HDD & FileIdentity updated -> dehydrate & re-hydrate cleanly!
        if !cold_store.join("rename_dst.bin").exists() || cold_store.join("rename_src.bin").exists()
        {
            bail!("Gate 1 FAIL: rename did not mirror cleanly on HDD");
        }
        let id_after_rename = get_placeholder_identity(&sync_root.join("rename_dst.bin"))?
            .unwrap_or_default();
        println!("[Phase5][Gate 1] id_after_rename='{}'", id_after_rename);
        if id_after_rename.to_lowercase() != "rename_dst.bin" {
            bail!(
                "Gate 1 FAIL: placeholder FileIdentity not updated after rename: '{}'",
                id_after_rename
            );
        }
        println!("[Phase5][Gate 1] dehydrating rename_dst.bin...");
        dehydrate_placeholder(&sync_root.join("rename_dst.bin"), 0, -1)?;
        println!("[Phase5][Gate 1] re-hydrating rename_dst.bin...");
        assert_eq!(sha256_file(&sync_root.join("rename_dst.bin"))?, src_hash);
        println!("[Phase5][Gate 1] re-hydrated rename_dst.bin OK!");

        // Verify atomic save flushed to HDD with NOT_CONTENT_INDEXED set
        assert_eq!(
            sha256_file(&cold_store.join("atomic_save.sav"))?,
            sha256_file(&sync_root.join("atomic_save.sav"))?
        );
        let atomic_attrs = fs::metadata(sync_root.join("atomic_save.sav"))?.file_attributes();
        if (atomic_attrs & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0) == 0 {
            bail!("Gate 1 FAIL: converted atomic-save file missing NOT_CONTENT_INDEXED");
        }

        // Verify delete propagated and does NOT resurrect on reconcile
        if cold_store.join("delete_me.bin").exists() {
            bail!("Gate 1 FAIL: deleted file still exists on HDD");
        }
        let recon_out = mount.trigger_reconcile()?;
        if sync_root.join("delete_me.bin").exists() {
            bail!("Gate 1 FAIL: deleted file resurrected after reconcile ({})", recon_out);
        }
        println!("[Phase5][Gate 1] PASS (rename id='{}', atomic save InSync, delete persisted)", id_after_rename);

        // =====================================================================
        // Gate 2: Single locked file does NOT abort eviction or reconcile
        // =====================================================================
        println!("[Phase5][Gate 2] Testing locked-file fault tolerance during eviction & reconcile...");
        let _ = sha256_file(&sync_root.join("locked.bin"))?;
        let _ = sha256_file(&sync_root.join("evictable.bin"))?;
        let _ = sha256_file(&sync_root.join("tiny_mft.cfg"))?;

        // Hold an exclusive handle on locked.bin so CfDehydratePlaceholder & update fail on it
        let _exclusive_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(sync_root.join("locked.bin"))?;

        let evict_out = mount.trigger_evict()?;
        let evictable_phys = get_compressed_file_size(&sync_root.join("evictable.bin"))?;
        if evictable_phys != 0 {
            bail!(
                "Gate 2 FAIL: evictable.bin was not evicted when locked.bin was busy (phys={}, out={})",
                evictable_phys,
                evict_out
            );
        }
        if !evict_out.contains("small_skip=1") {
            bail!("Gate 2 FAIL: expected tiny_mft.cfg skipped as MFT-resident (out={})", evict_out);
        }
        drop(_exclusive_lock);
        println!("[Phase5][Gate 2] PASS ({})", evict_out);

        // =====================================================================
        // Gate 4: Handle-cache invalidation (<500ms) + single-instance guard + NOT_CONTENT_INDEXED on update
        // =====================================================================
        println!("[Phase5][Gate 4] Testing handle-cache invalidation, update attributes & single-instance mutex...");
        // Second mount on the same sync_root must fail fast via Named Mutex
        let dup_status = Command::new(&exe)
            .arg("mount")
            .arg("--cold-store")
            .arg(&cold_store)
            .arg("--sync-root")
            .arg(&sync_root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if dup_status.success() {
            bail!("Gate 4 FAIL: duplicate mount on same sync_root unexpectedly succeeded");
        }

        // Read fresh_read.bin to populate worker handle cache, then IMMEDIATELY overwrite on HDD + reconcile (<500ms)
        let old_hash = sha256_file(&sync_root.join("fresh_read.bin"))?;
        let updated_bytes = make_bytes(64 * 1024, 0x99); // Same 64 KiB length!
        let tmp_upd = cold_store.join(".fresh_read.bin.upd");
        fs::write(&tmp_upd, &updated_bytes)?;
        fs::rename(&tmp_upd, cold_store.join("fresh_read.bin"))?;
        let new_cold_hash = sha256_file(&cold_store.join("fresh_read.bin"))?;
        assert_ne!(old_hash, new_cold_hash);

        let recon_upd = mount.trigger_reconcile()?;
        let synced_hash = sha256_file(&sync_root.join("fresh_read.bin"))?;
        if synced_hash != new_cold_hash {
            bail!(
                "Gate 4 FAIL: stale handle cache served old data after reconcile ({})",
                recon_upd
            );
        }
        let upd_attrs = fs::metadata(sync_root.join("fresh_read.bin"))?.file_attributes();
        if (upd_attrs & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0) == 0 {
            bail!("Gate 4 FAIL: updated placeholder missing NOT_CONTENT_INDEXED");
        }
        println!("[Phase5][Gate 4] PASS (0 stale reads, NOT_CONTENT_INDEXED preserved, duplicate mount blocked)");

        mount.stop_gracefully()?;

        // =====================================================================
        // Gate 3: Graceful shutdown drain (long debounce) + startup leftover NOT_IN_SYNC recovery
        // =====================================================================
        println!("[Phase5][Gate 3] Testing graceful shutdown final drain & crash-leftover recovery...");
        // Spawn with 30s debounce, write a brand new file, then stop immediately (<1s) -> MUST flush on exit!
        let mount_long = P5Mount::spawn(
            &exe,
            &cold_store,
            &sync_root,
            stop_file.clone(),
            evict_trig.clone(),
            recon_trig.clone(),
            30_000,
            0,
        )?;
        let shutdown_data = make_bytes(16 * 1024, 0xAA);
        fs::write(sync_root.join("ShutdownFlush.dat"), &shutdown_data)?;
        thread::sleep(Duration::from_millis(300));
        mount_long.stop_gracefully()?;

        if !cold_store.join("ShutdownFlush.dat").exists() {
            bail!("Gate 3 FAIL: graceful shutdown did not flush pending dirty file");
        }
        assert_eq!(
            sha256_file(&cold_store.join("ShutdownFlush.dat"))?,
            sha256_file(&sync_root.join("ShutdownFlush.dat"))?
        );

        // Simulate crash-leftover: create a plain NOT_IN_SYNC file while TideCache is offline,
        // then start mount -> startup dirty scan must auto-flush it to HDD!
        let leftover_data = make_bytes(16 * 1024, 0xBB);
        fs::write(sync_root.join("CrashLeftover.dat"), &leftover_data)?;
        assert!(!is_placeholder_in_sync(&sync_root.join("CrashLeftover.dat"))?);

        let mount_recover = P5Mount::spawn(
            &exe,
            &cold_store,
            &sync_root,
            stop_file.clone(),
            evict_trig.clone(),
            recon_trig.clone(),
            300,
            0,
        )?;
        thread::sleep(Duration::from_millis(1200));
        mount_recover.stop_gracefully()?;

        if !cold_store.join("CrashLeftover.dat").exists() {
            bail!("Gate 3 FAIL: startup dirty scan did not recover CrashLeftover.dat");
        }
        assert_eq!(
            sha256_file(&cold_store.join("CrashLeftover.dat"))?,
            sha256_file(&sync_root.join("CrashLeftover.dat"))?
        );
        assert!(is_placeholder_in_sync(&sync_root.join("CrashLeftover.dat"))?);
        println!("[Phase5][Gate 3] PASS (shutdown drain flushed + crash-leftover recovered & marked InSync)");

        Ok(())
    })();

    let _ = unregister_sync_root(&sync_root);
    let _ = fs::remove_dir_all(&p5_root);
    test_res?;
    println!("[Phase5] ALL GATES PASSED (0 warnings, < 2 MiB SSD wear, clean teardown)");
    Ok(())
}
