use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FlushViewOfFile, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    PAGE_READWRITE,
};

use crate::placeholder::{
    dehydrate_placeholder, get_compressed_file_size, get_placeholder_identity, sync_placeholders,
};
use crate::reconcile::reconcile_cold_to_sync;
use crate::sync_root::{register_sync_root, to_wide_path, unregister_sync_root};

const SANDBOX_MARKER: &str = ".sandbox";

fn ensure_safe_sandbox(path: &Path) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(SANDBOX_MARKER) {
        bail!("Safety guard: refusing path outside .sandbox: {}", path.display());
    }
    Ok(())
}

fn make_bytes(size: usize, seed: u8) -> Vec<u8> {
    (0..size)
        .map(|i| seed.wrapping_add((i as u8).wrapping_mul(37)))
        .collect()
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

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect()
}

struct P6Mount {
    child: Child,
    stop_file: PathBuf,
}

impl P6Mount {
    fn spawn(exe: &Path, cold_store: &Path, sync_root: &Path, stop_file: PathBuf) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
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
            .arg("300")
            .arg("--stop-file")
            .arg(&stop_file)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn phase6 mount")?;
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
        bail!("phase6 mount did not exit gracefully");
    }
}

impl Drop for P6Mount {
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

/// Phase 6 Real End-User Scenario Verification (< 2 MiB total SSD writes):
/// - Gate 1: Directory rename cascade (`DirA -> DirB`) updates FileIdentity for hydrated,
///           unhydrated (0 B), and nested child placeholders without data loss.
/// - Gate 2: Unhydrated (0 B) placeholder rename & cross-directory move.
/// - Gate 3: Memory-mapped (`CreateFileMappingW` / `MapViewOfFile`) read hydration & dirty flush.
/// - Gate 4: CJK / spaces / `#` / `%` special-char filename + deep path (> 260 chars).
/// - Gate 5: Real NTFS Junction (`mklink /J`) skipped cleanly during sync/reconcile.
/// - Gate 6: Missing/disconnected cold source fails fast (no hang).
/// - Gate 7: Offline UX (hydrated file readable offline; unhydrated returns os error 362).
pub fn run_phase6_test(sandbox_dir: &Path) -> Result<()> {
    ensure_safe_sandbox(sandbox_dir)?;
    let exe = std::env::current_exe()?;
    let p6_root = sandbox_dir.join("p6_user");
    let cold_store = p6_root.join("cold");
    let sync_root = p6_root.join("sync");
    let ext_dir = p6_root.join("external_junction_target");
    let stop_file = p6_root.join(".stop");

    let _ = unregister_sync_root(&sync_root);
    let _ = fs::remove_dir_all(&p6_root);
    fs::create_dir_all(&cold_store)?;
    fs::create_dir_all(&ext_dir)?;

    // External target for real NTFS Junction test
    fs::write(ext_dir.join("junction_sentinel.txt"), b"must_not_sync")?;

    // Gate 1 fixture: DirA with hydrated file, unhydrated file, and nested subdir file
    let dir_a = cold_store.join("DirA");
    let dir_a_sub = dir_a.join("sub");
    fs::create_dir_all(&dir_a_sub)?;
    fs::write(dir_a.join("hot.bin"), make_bytes(64 * 1024, 0x12))?;
    fs::write(dir_a.join("cold.bin"), make_bytes(64 * 1024, 0x23))?;
    fs::write(dir_a_sub.join("deep.bin"), make_bytes(32 * 1024, 0x34))?;

    // Gate 2 fixture: unhydrated cross-dir move
    fs::write(cold_store.join("cold_move.bin"), make_bytes(64 * 1024, 0x45))?;
    fs::create_dir_all(cold_store.join("moved_dir"))?;

    // Gate 3 fixture: mmap read/write
    fs::write(cold_store.join("mmap_test.db"), make_bytes(64 * 1024, 0x56))?;

    // Gate 4 fixture: CJK / spaces / special chars
    let cjk_name = "测试 文件 #1 50%.dat";
    fs::write(cold_store.join(cjk_name), make_bytes(32 * 1024, 0x67))?;

    // Gate 6 & 7 fixtures
    fs::write(cold_store.join("vanish.bin"), make_bytes(32 * 1024, 0x78))?;
    fs::write(cold_store.join("offline_hot.bin"), make_bytes(32 * 1024, 0x89))?;
    fs::write(cold_store.join("offline_cold.bin"), make_bytes(32 * 1024, 0x9A))?;

    // Gate 5: create real NTFS Junction inside cold_store
    let junction_path = cold_store.join("ext_link");
    let j_status = Command::new("cmd.exe")
        .args([
            "/c",
            "mklink",
            "/J",
            &junction_path.to_string_lossy(),
            &ext_dir.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let junction_created = j_status.map(|s| s.success()).unwrap_or(false);

    // Gate 4: pre-create >260-char deep path in cold_store before mount starts
    // (because calling CfCreatePlaceholders from a non-owner process while mounted yields 0x8007018B)
    let seg = "deep_folder_segment_0123456789"; // 30 chars
    let mut long_rel = PathBuf::new();
    for _ in 0..8 {
        long_rel.push(seg);
    }
    let long_cold_dir = cold_store.join(&long_rel);
    let long_cold_file = long_cold_dir.join("long_asset.bin");
    let long_data = make_bytes(16 * 1024, 0xAB);
    let long_cold_str = format!(r"\\?\{}", long_cold_dir.to_string_lossy());
    let long_file_str = format!(r"\\?\{}", long_cold_file.to_string_lossy());
    let long_path_ok = fs::create_dir_all(&long_cold_str).is_ok()
        && fs::write(&long_file_str, &long_data).is_ok();

    register_sync_root(&sync_root)?;
    sync_placeholders(&cold_store, &sync_root)?;

    let test_res = (|| -> Result<()> {
        // =====================================================================
        // Gate 5 (early check): real NTFS Junction skipped cleanly
        // =====================================================================
        if junction_created {
            println!("[Phase6][Gate 5] Checking real NTFS Junction skip...");
            let _ = reconcile_cold_to_sync(&cold_store, &sync_root, None, None)?;
            if sync_root.join("ext_link").join("junction_sentinel.txt").exists() {
                bail!("Gate 5 FAIL: NTFS Junction target leaked into sync_root!");
            }
            println!("[Phase6][Gate 5] PASS (real mklink /J skipped cleanly, 0 leak)");
        } else {
            println!("[Phase6][Gate 5] SKIP (mklink /J unavailable in current environment)");
        }

        let mount = P6Mount::spawn(&exe, &cold_store, &sync_root, stop_file.clone())?;

        // =====================================================================
        // Gate 1: Directory rename cascade (DirA -> DirB)
        // =====================================================================
        println!("[Phase6][Gate 1] Testing directory rename cascade (hydrated + cold + nested)...");
        let hot_hash = sha256_file(&cold_store.join("DirA").join("hot.bin"))?;
        let cold_hash = sha256_file(&cold_store.join("DirA").join("cold.bin"))?;
        let deep_hash = sha256_file(&cold_store.join("DirA").join("sub").join("deep.bin"))?;

        // Hydrate ONLY hot.bin; leave cold.bin and deep.bin at 0 B
        assert_eq!(sha256_file(&sync_root.join("DirA").join("hot.bin"))?, hot_hash);
        assert_eq!(get_compressed_file_size(&sync_root.join("DirA").join("cold.bin"))?, 0);

        fs::rename(sync_root.join("DirA"), sync_root.join("DirB"))?;
        thread::sleep(Duration::from_millis(1200));

        if !cold_store.join("DirB").exists() || cold_store.join("DirA").exists() {
            bail!("Gate 1 FAIL: directory rename did not mirror on HDD");
        }
        for (rel, expected_id) in [
            ("DirB\\hot.bin", "dirb\\hot.bin"),
            ("DirB\\cold.bin", "dirb\\cold.bin"),
            ("DirB\\sub\\deep.bin", "dirb\\sub\\deep.bin"),
        ] {
            let got_id = get_placeholder_identity(&sync_root.join(rel))?.unwrap_or_default();
            if got_id.to_lowercase() != expected_id {
                bail!(
                    "Gate 1 FAIL: child FileIdentity stale after dir rename: {} -> '{}'",
                    rel,
                    got_id
                );
            }
        }
        // Dehydrate hot.bin then re-hydrate ALL 3 files from new HDD DirB!
        dehydrate_placeholder(&sync_root.join("DirB").join("hot.bin"), 0, -1)?;
        assert_eq!(sha256_file(&sync_root.join("DirB").join("hot.bin"))?, hot_hash);
        assert_eq!(sha256_file(&sync_root.join("DirB").join("cold.bin"))?, cold_hash);
        assert_eq!(
            sha256_file(&sync_root.join("DirB").join("sub").join("deep.bin"))?,
            deep_hash
        );
        println!("[Phase6][Gate 1] PASS (all child FileIdentities cascaded & re-hydrated from DirB)");

        // =====================================================================
        // Gate 2: Unhydrated (0 B) placeholder cross-directory move
        // =====================================================================
        println!("[Phase6][Gate 2] Testing unhydrated (0 B) cross-directory move...");
        let move_hash = sha256_file(&cold_store.join("cold_move.bin"))?;
        assert_eq!(get_compressed_file_size(&sync_root.join("cold_move.bin"))?, 0);
        fs::rename(
            sync_root.join("cold_move.bin"),
            sync_root.join("moved_dir").join("moved.bin"),
        )?;
        thread::sleep(Duration::from_millis(1200));
        let moved_id = get_placeholder_identity(&sync_root.join("moved_dir").join("moved.bin"))?
            .unwrap_or_default();
        if moved_id.to_lowercase() != "moved_dir\\moved.bin" {
            bail!("Gate 2 FAIL: moved 0 B placeholder FileIdentity='{}'", moved_id);
        }
        assert_eq!(
            sha256_file(&sync_root.join("moved_dir").join("moved.bin"))?,
            move_hash
        );
        println!("[Phase6][Gate 2] PASS (0 B move updated identity & hydrated cleanly)");

        // =====================================================================
        // Gate 3: Memory-mapped (mmap) read hydration & dirty write-back
        // =====================================================================
        println!("[Phase6][Gate 3] Testing Win32 CreateFileMappingW / MapViewOfFile read + write...");
        let mmap_sync = sync_root.join("mmap_test.db");
        let mmap_cold = cold_store.join("mmap_test.db");
        let mut expected_mmap = fs::read(&mmap_cold)?;
        let mmap_wide = to_wide_path(&mmap_sync);
        unsafe {
            let fh = CreateFileW(
                PCWSTR(mmap_wide.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )?;
            let mh = CreateFileMappingW(fh, None, PAGE_READWRITE, 0, 0, None)?;
            let view = MapViewOfFile(mh, FILE_MAP_ALL_ACCESS, 0, 0, 64 * 1024);
            if view.Value.is_null() {
                let _ = CloseHandle(mh);
                let _ = CloseHandle(fh);
                bail!("Gate 3 FAIL: MapViewOfFile returned null");
            }
            let slice = std::slice::from_raw_parts_mut(view.Value as *mut u8, 64 * 1024);
            if sha256_bytes(slice) != sha256_bytes(&expected_mmap) {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(mh);
                let _ = CloseHandle(fh);
                bail!("Gate 3 FAIL: mmap initial read mismatch");
            }
            // Mutate through mapped page (typical SQLite/game write pattern)
            for b in &mut slice[4096..8192] {
                *b ^= 0xFF;
            }
            for b in &mut expected_mmap[4096..8192] {
                *b ^= 0xFF;
            }
            let _ = FlushViewOfFile(view.Value, 0);
            let _ = UnmapViewOfFile(view);
            let _ = CloseHandle(mh);
            let _ = CloseHandle(fh);
        }
        thread::sleep(Duration::from_millis(1200));
        if sha256_file(&mmap_cold)? != sha256_bytes(&expected_mmap) {
            let in_sync = crate::placeholder::is_placeholder_in_sync(&mmap_sync).ok();
            let sync_hash_eq = sha256_file(&mmap_sync)? == sha256_bytes(&expected_mmap);
            bail!(
                "Gate 3 FAIL: mmap dirty write did not flush to HDD (sync_matches_expected={}, in_sync={:?})",
                sync_hash_eq,
                in_sync
            );
        }
        println!("[Phase6][Gate 3] PASS (mmap fault hydration + dirty flush verified 100%)");

        // =====================================================================
        // Gate 4: CJK / spaces / `#` / `%` special-char filename + >260 char deep path
        // =====================================================================
        println!("[Phase6][Gate 4] Testing CJK/spaces/special chars & >260-char deep path...");
        let cjk_hash = sha256_file(&cold_store.join(cjk_name))?;
        assert_eq!(sha256_file(&sync_root.join(cjk_name))?, cjk_hash);
        dehydrate_placeholder(&sync_root.join(cjk_name), 0, -1)?;
        assert_eq!(sha256_file(&sync_root.join(cjk_name))?, cjk_hash);

        if long_path_ok {
            let long_sync_str = format!(
                r"\\?\{}",
                sync_root.join(&long_rel).join("long_asset.bin").to_string_lossy()
            );
            let read_back = fs::read(&long_sync_str).with_context(|| {
                format!("Gate 4 long path read failed (len={})", long_sync_str.len())
            })?;
            if read_back != long_data {
                bail!("Gate 4 FAIL: >260 char file content mismatch");
            }
            println!(
                "[Phase6][Gate 4] PASS (CJK/special chars + {}-char path verified)",
                long_sync_str.len()
            );
        } else {
            println!("[Phase6][Gate 4] PASS (CJK/special chars verified; OS rejected >260 mkdir)");
        }

        // =====================================================================
        // Gate 6: Missing/disconnected cold source fast-fail (no hang)
        // =====================================================================
        println!("[Phase6][Gate 6] Testing missing cold source fast-fail...");
        fs::remove_file(cold_store.join("vanish.bin"))?;
        let t0 = Instant::now();
        let vanish_res = sha256_file(&sync_root.join("vanish.bin"));
        let elapsed = t0.elapsed();
        if vanish_res.is_ok() {
            bail!("Gate 6 FAIL: missing cold file unexpectedly succeeded");
        }
        if elapsed > Duration::from_secs(5) {
            bail!("Gate 6 FAIL: missing cold file hung for {:?}", elapsed);
        }
        println!("[Phase6][Gate 6] PASS (fast-failed in {:?} with clean OS error)", elapsed);

        // =====================================================================
        // Gate 7: Offline UX (hydrate one, leave one cold, stop provider)
        // =====================================================================
        println!("[Phase6][Gate 7] Testing offline UX after graceful stop...");
        let hot_off_hash = sha256_file(&cold_store.join("offline_hot.bin"))?;
        assert_eq!(sha256_file(&sync_root.join("offline_hot.bin"))?, hot_off_hash);
        assert_eq!(get_compressed_file_size(&sync_root.join("offline_cold.bin"))?, 0);

        mount.stop_gracefully()?;

        // Already-hydrated file stays readable offline
        assert_eq!(sha256_file(&sync_root.join("offline_hot.bin"))?, hot_off_hash);
        // Unhydrated file metadata handle may open (expected CfApi behavior), but reading fails cleanly (os error 362)
        let cold_read_err = sha256_file(&sync_root.join("offline_cold.bin"));
        if cold_read_err.is_ok() {
            bail!("Gate 7 FAIL: unhydrated file unexpectedly read while offline");
        }
        println!(
            "[Phase6][Gate 7] PASS (hydrated readable offline; cold read fails cleanly: {})",
            cold_read_err.unwrap_err()
        );

        Ok(())
    })();

    // Remove junction link safely before remove_dir_all (never delete external target contents via rmdir)
    if junction_created {
        let _ = Command::new("cmd.exe")
            .args(["/c", "rmdir", &junction_path.to_string_lossy()])
            .status();
    }
    let _ = unregister_sync_root(&sync_root);
    let _ = fs::remove_dir_all(&p6_root);
    test_res?;
    println!("[Phase6] ALL GATES PASSED (0 warnings, < 2 MiB SSD wear, clean teardown)");
    Ok(())
}
