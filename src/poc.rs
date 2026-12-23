use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::placeholder::{dehydrate_placeholder, get_compressed_file_size, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

const MIB: u64 = 1024 * 1024;
const SANDBOX_MARKER: &str = ".sandbox";

fn ensure_safe_sandbox(path: &Path) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(SANDBOX_MARKER) {
        bail!(
            "Safety guard: refusing to mutate/clean path outside .sandbox: {}",
            path.display()
        );
    }
    Ok(())
}

/// Generate a deterministic pseudo-random file only if missing or size differs,
/// avoiding redundant SSD writes (TBW protection).
fn ensure_deterministic_file(path: &Path, size_bytes: u64) -> Result<bool> {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() == size_bytes {
            return Ok(false); // reused existing file, 0 bytes written
        }
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(4 * MIB as usize, file);

    // xorshift64* deterministic pseudo-random bytes so NTFS compression/sparse won't collapse it
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut buf = vec![0u8; MIB as usize];
    let mut remaining = size_bytes;

    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        for word in buf[..chunk].chunks_exact_mut(8) {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let val = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            word.copy_from_slice(&val.to_le_bytes());
        }
        writer.write_all(&buf[..chunk])?;
        remaining -= chunk as u64;
    }
    writer.flush()?;
    Ok(true)
}

fn sha256_range(path: &Path, offset: u64, len: u64) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for sha256_range", path.display()))?;
    file.seek(SeekFrom::Start(offset))?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            bail!(
                "unexpected EOF in {} at offset {} (remaining {})",
                path.display(),
                offset + (len - remaining),
                remaining
            );
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{:02x}", b)).collect())
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_mount_child(
    exe: &Path,
    cold_store: &Path,
    sync_root: &Path,
    stop_file: Option<&Path>,
) -> Result<ChildGuard> {
    let mut cmd = Command::new(exe);
    cmd.arg("mount")
        .arg("--cold-store")
        .arg(cold_store)
        .arg("--sync-root")
        .arg(sync_root);
    if let Some(sf) = stop_file {
        cmd.arg("--stop-file").arg(sf);
    }
    let child = cmd
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("failed to spawn mount child process")?;

    // Give CfConnectSyncRoot a moment to become active
    std::thread::sleep(Duration::from_millis(800));
    Ok(ChildGuard(child))
}

pub fn run_poc(sandbox_dir: &Path, size_mb: u64, keep_sandbox: bool) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;

    let cold_store = sandbox_dir.join("cold_store");
    let sync_root = sandbox_dir.join("sync_root");

    // Clean sync_root only; reuse cold_store if matching size to protect SSD TBW
    let _ = unregister_sync_root(&sync_root);
    if sync_root.exists() {
        fs::remove_dir_all(&sync_root)
            .with_context(|| format!("failed to clean {}", sync_root.display()))?;
    }
    fs::create_dir_all(&cold_store)?;
    fs::create_dir_all(&sync_root)?;

    let file_size = size_mb * MIB;
    let rel_big = PathBuf::from("games")
        .join("pak0")
        .join(format!("world_{}mb.pak", size_mb));
    let rel_small = PathBuf::from("games").join("meta").join("manifest.txt");

    let cold_big = cold_store.join(&rel_big);
    let cold_small = cold_store.join(&rel_small);
    let sync_big = sync_root.join(&rel_big);

    println!(
        "=== TideCache Phase 0 POC (test file size: {} MiB) ===",
        size_mb
    );
    let created = ensure_deterministic_file(&cold_big, file_size)?;
    println!(
        "[Setup] cold_store {} ({})",
        cold_big.display(),
        if created {
            "generated once"
        } else {
            "reused existing, 0 B SSD write"
        }
    );
    if !cold_small.exists() {
        if let Some(p) = cold_small.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&cold_small, b"TideCache Phase 0 manifest\n")?;
    }

    let read_len: u64 = 4 * MIB;
    let offset1: u64 = if size_mb >= 512 { 256 * MIB } else { 4 * MIB };
    let offset2: u64 = if size_mb >= 768 { 512 * MIB } else { 8 * MIB };
    if offset2 + read_len > file_size {
        bail!("size_mb ({}) too small for two 4 MiB test ranges", size_mb);
    }

    let expected_hash_1 = sha256_range(&cold_big, offset1, read_len)?;
    let expected_hash_1_inner = sha256_range(&cold_big, offset1 + 64 * 1024, 2 * MIB)?;
    let expected_hash_2 = sha256_range(&cold_big, offset2, read_len)?;

    let current_exe = std::env::current_exe()?;

    let test_result = (|| -> Result<()> {
        // Gate 1: Register Sync Root (standard user, no UAC)
        println!("[Gate 1] Registering Sync Root: {}", sync_root.display());
        register_sync_root(&sync_root)?;
        println!("[Gate 1] PASS - CfRegisterSyncRoot succeeded");

        // Gate 2: Create placeholders & verify ~0 B physical footprint
        println!("[Gate 2] Creating placeholders for multi-level dirs & big file...");
        let stats = sync_placeholders(&cold_store, &sync_root)?;
        let logical_size = fs::metadata(&sync_big)?.len();
        let initial_phys = get_compressed_file_size(&sync_big)?;
        println!(
            "[Gate 2] Created {} dirs, {} files | logical={} B | physical={} B",
            stats.dirs_created, stats.files_created, logical_size, initial_phys
        );
        if logical_size != file_size {
            bail!("logical size mismatch: {} != {}", logical_size, file_size);
        }
        if initial_phys >= 64 * 1024 {
            bail!("initial physical size too large: {} B", initial_phys);
        }
        println!("[Gate 2] PASS - Placeholder logical size matches and physical size ~0 B");

        // Gate 3: Partial hydration (4 MiB read out of large file)
        println!(
            "[Gate 3] Spawning mount process & reading 4 MiB at offset {} MiB...",
            offset1 / MIB
        );
        let child = spawn_mount_child(&current_exe, &cold_store, &sync_root, None)?;

        let actual_hash_1 = sha256_range(&sync_big, offset1, read_len)?;
        std::thread::sleep(Duration::from_millis(300));
        let hydrated_phys = get_compressed_file_size(&sync_big)?;
        println!(
            "[Gate 3] SHA-256 match={} | physical after 4 MiB read={} B ({:.2} MiB)",
            actual_hash_1 == expected_hash_1,
            hydrated_phys,
            hydrated_phys as f64 / MIB as f64
        );
        if actual_hash_1 != expected_hash_1 {
            bail!("Gate 3 SHA-256 mismatch!");
        }
        if hydrated_phys < read_len / 2 || hydrated_phys > 16 * MIB {
            bail!(
                "Gate 3 physical size out of partial hydration bounds: {} B",
                hydrated_phys
            );
        }
        println!("[Gate 3] PASS - Partial hydration verified (exact SHA-256 & bounded SSD footprint)");

        // Gate 4: Dehydrate & re-hydrate
        println!("[Gate 4] Dehydrating placeholder and verifying physical size drops to 0 B...");
        dehydrate_placeholder(&sync_big, 0, -1)?;
        let dehydrated_phys = get_compressed_file_size(&sync_big)?;
        println!("[Gate 4] Physical size after dehydrate = {} B", dehydrated_phys);
        if dehydrated_phys != 0 {
            bail!("Gate 4 expected 0 B after dehydrate, got {} B", dehydrated_phys);
        }

        let rehydrated_hash_1 = sha256_range(&sync_big, offset1, read_len)?;
        // Wait briefly for any OS read-ahead callbacks to settle cleanly
        std::thread::sleep(Duration::from_millis(600));
        let rehydrated_phys = get_compressed_file_size(&sync_big)?;
        println!(
            "[Gate 4] Re-hydrated SHA-256 match={} | physical={} B ({:.2} MiB)",
            rehydrated_hash_1 == expected_hash_1,
            rehydrated_phys,
            rehydrated_phys as f64 / MIB as f64
        );
        if rehydrated_hash_1 != expected_hash_1 {
            bail!("Gate 4 re-hydration SHA-256 mismatch!");
        }
        println!("[Gate 4] PASS - Dehydration released space to 0 B and re-hydration succeeded");

        // Gate 5: Hard-kill mount process, verify already-hydrated range readable, restart & read unhydrated range
        println!("[Gate 5] Hard-killing mount process (PID {})...", child.0.id());
        drop(child);
        std::thread::sleep(Duration::from_millis(400));

        // Read strictly inside the already-hydrated 4 MiB range (offset+64KiB, len=2MiB)
        // so OS sequential read-ahead never crosses into unhydrated territory while offline.
        let post_kill_hash_1 = sha256_range(&sync_big, offset1 + 64 * 1024, 2 * MIB)?;
        if post_kill_hash_1 != expected_hash_1_inner {
            bail!("Gate 5 already-hydrated range failed to read after process kill!");
        }
        println!("[Gate 5] Already-hydrated range readable while offline: OK");

        println!(
            "[Gate 5] Restarting mount process & reading unhydrated 4 MiB at offset {} MiB...",
            offset2 / MIB
        );
        let stop_file = sandbox_dir.join(".mount2.stop");
        let _ = fs::remove_file(&stop_file);
        let mut child2 =
            spawn_mount_child(&current_exe, &cold_store, &sync_root, Some(&stop_file))?;
        let actual_hash_2 = sha256_range(&sync_big, offset2, read_len)?;
        std::thread::sleep(Duration::from_millis(400));
        let phys_after_2 = get_compressed_file_size(&sync_big)?;
        // Gracefully disconnect mount2 via stop-file
        let _ = fs::write(&stop_file, b"stop");
        for _ in 0..30 {
            if let Ok(Some(_)) = child2.0.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(child2);
        let _ = fs::remove_file(&stop_file);

        println!(
            "[Gate 5] Unhydrated range SHA-256 match={} | physical={} B ({:.2} MiB)",
            actual_hash_2 == expected_hash_2,
            phys_after_2,
            phys_after_2 as f64 / MIB as f64
        );
        if actual_hash_2 != expected_hash_2 {
            bail!("Gate 5 unhydrated range SHA-256 mismatch after restart!");
        }
        println!("[Gate 5] PASS - Crash recovery & reconnect hydration verified");

        Ok(())
    })();

    // Always clean up sync_root registration; keep cold_store if requested (or default reuse)
    let unreg_res = unregister_sync_root(&sync_root);
    if !keep_sandbox && sync_root.exists() {
        let _ = fs::remove_dir_all(&sync_root);
    }

    test_result?;
    unreg_res?;
    println!("[Cleanup] CfUnregisterSyncRoot succeeded, no registry leftovers.");
    println!("=== ALL 5 PHASE-0 GATES PASSED ===");
    Ok(())
}
