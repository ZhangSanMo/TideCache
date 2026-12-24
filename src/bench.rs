use anyhow::{bail, Context, Result};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, WriteFile, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL,
    FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING,
};

use crate::placeholder::{get_compressed_file_size, sync_placeholders};
use crate::sync_root::{register_sync_root, unregister_sync_root};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const SECTOR_ALIGN: usize = 4096;

/// 4 KiB-aligned buffer required for Windows FILE_FLAG_NO_BUFFERING direct disk I/O.
struct AlignedBuf {
    ptr: *mut u8,
    layout: Layout,
}

unsafe impl Send for AlignedBuf {}

impl AlignedBuf {
    fn new(size: usize) -> Self {
        let aligned_size = size.div_ceil(SECTOR_ALIGN) * SECTOR_ALIGN;
        let layout = Layout::from_size_align(aligned_size, SECTOR_ALIGN).unwrap();
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            panic!("AlignedBuf allocation failed for {} bytes", aligned_size);
        }
        Self { ptr, layout }
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.layout.size()) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

fn to_wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn open_handle(path: &Path, write: bool, no_buffering: bool) -> Result<HANDLE> {
    let wide = to_wide(path);
    // Note: FILE_FLAG_NO_BUFFERING rejects FILE_APPEND_DATA (included in FILE_GENERIC_WRITE),
    // so request FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES explicitly.
    let access = if write {
        FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0
    } else {
        FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0
    };
    let disp = if write { CREATE_ALWAYS } else { OPEN_EXISTING };
    let flags = if no_buffering {
        FILE_FLAG_NO_BUFFERING
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    let h = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            disp,
            flags,
            None,
        )
        .with_context(|| format!("CreateFileW failed for {}", path.display()))?
    };
    Ok(h)
}

fn read_at(handle: HANDLE, offset: u64, buf: &mut [u8]) -> Result<()> {
    unsafe {
        SetFilePointerEx(handle, offset as i64, None, FILE_BEGIN)
            .context("SetFilePointerEx failed")?;
        let mut total = 0usize;
        while total < buf.len() {
            let mut n: u32 = 0;
            ReadFile(handle, Some(&mut buf[total..]), Some(&mut n), None)
                .context("ReadFile failed")?;
            if n == 0 {
                bail!("unexpected EOF at offset {}", offset + total as u64);
            }
            total += n as usize;
        }
    }
    Ok(())
}

/// Write a deterministic file using FILE_FLAG_NO_BUFFERING so Windows RAM page cache
/// is NOT populated (ensuring Direct HDD & Cold benchmarks measure true disk I/O).
fn write_unbuffered_fixture(path: &Path, size_bytes: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let handle = open_handle(path, true, true)?;
    let mut buf = AlignedBuf::new(1024 * 1024); // 1 MiB aligned chunks
    let mut written = 0u64;
    let mut chunk_idx = 0u64;

    let res = (|| -> Result<()> {
        while written < size_bytes {
            let to_write = ((size_bytes - written) as usize).min(buf.as_slice().len());
            let slice = &mut buf.as_mut_slice()[..to_write];
            for (i, b) in slice.iter_mut().enumerate() {
                *b = ((chunk_idx.wrapping_mul(131) ^ (i as u64).wrapping_mul(17)) & 0xFF) as u8;
            }
            let mut n: u32 = 0;
            unsafe {
                WriteFile(handle, Some(slice), Some(&mut n), None)
                    .context("WriteFile(NO_BUFFERING) failed")?;
            }
            if n as usize != to_write {
                bail!("short unbuffered write: {} != {}", n, to_write);
            }
            written += to_write as u64;
            chunk_idx += 1;
        }
        Ok(())
    })();

    unsafe {
        let _ = CloseHandle(handle);
    }
    res
}

fn fnv1a_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Debug, Clone)]
struct BenchMetric {
    total_bytes: u64,
    ops: usize,
    elapsed: Duration,
    p50_ms: f64,
    p95_ms: f64,
    checksum: u64,
}

impl BenchMetric {
    fn mb_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64().max(1e-9);
        (self.total_bytes as f64 / MIB as f64) / secs
    }

    fn iops(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64().max(1e-9);
        self.ops as f64 / secs
    }
}

fn percentile_ms(sorted_us: &[u128], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() as f64 - 1.0) * pct).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)] as f64 / 1000.0
}

fn run_single_thread_workload(
    path: &Path,
    ranges: &[(u64, usize)],
    no_buffering: bool,
) -> Result<BenchMetric> {
    let max_len = ranges.iter().map(|(_, l)| *l).max().unwrap_or(4096);
    let mut buf = AlignedBuf::new(max_len);
    let handle = open_handle(path, false, no_buffering)?;
    let mut latencies_us = Vec::with_capacity(ranges.len());
    let mut checksum = 0u64;
    let mut total_bytes = 0u64;

    let t_all = Instant::now();
    let res = (|| -> Result<()> {
        for &(off, len) in ranges {
            let t0 = Instant::now();
            read_at(handle, off, &mut buf.as_mut_slice()[..len])?;
            latencies_us.push(t0.elapsed().as_micros());
            checksum ^= fnv1a_hash(&buf.as_slice()[..len]);
            total_bytes += len as u64;
        }
        Ok(())
    })();
    let elapsed = t_all.elapsed();
    unsafe {
        let _ = CloseHandle(handle);
    }
    res?;

    latencies_us.sort_unstable();
    Ok(BenchMetric {
        total_bytes,
        ops: ranges.len(),
        elapsed,
        p50_ms: percentile_ms(&latencies_us, 0.50),
        p95_ms: percentile_ms(&latencies_us, 0.95),
        checksum,
    })
}

fn run_concurrent_workload(
    path: &Path,
    thread_ranges: &[Vec<(u64, usize)>],
    no_buffering: bool,
) -> Result<BenchMetric> {
    let t_all = Instant::now();
    let mut handles = Vec::new();
    for ranges in thread_ranges {
        let p = path.to_path_buf();
        let r = ranges.clone();
        handles.push(thread::spawn(move || -> Result<(Vec<u128>, u64, u64)> {
            let max_len = r.iter().map(|(_, l)| *l).max().unwrap_or(64 * 1024);
            let mut buf = AlignedBuf::new(max_len);
            let h = open_handle(&p, false, no_buffering)?;
            let mut lats = Vec::with_capacity(r.len());
            let mut csum = 0u64;
            let mut bytes = 0u64;
            let res = (|| -> Result<()> {
                for &(off, len) in &r {
                    let t0 = Instant::now();
                    read_at(h, off, &mut buf.as_mut_slice()[..len])?;
                    lats.push(t0.elapsed().as_micros());
                    csum ^= fnv1a_hash(&buf.as_slice()[..len]);
                    bytes += len as u64;
                }
                Ok(())
            })();
            unsafe {
                let _ = CloseHandle(h);
            }
            res?;
            Ok((lats, csum, bytes))
        }));
    }

    let mut all_lats = Vec::new();
    let mut total_csum = 0u64;
    let mut total_bytes = 0u64;
    for h in handles {
        let (lats, csum, bytes) = h.join().map_err(|_| anyhow::anyhow!("bench thread panicked"))??;
        all_lats.extend(lats);
        total_csum ^= csum;
        total_bytes += bytes;
    }
    let elapsed = t_all.elapsed();
    all_lats.sort_unstable();

    Ok(BenchMetric {
        total_bytes,
        ops: all_lats.len(),
        elapsed,
        p50_ms: percentile_ms(&all_lats, 0.50),
        p95_ms: percentile_ms(&all_lats, 0.95),
        checksum: total_csum,
    })
}

struct BenchMount {
    child: Child,
    stop_file: PathBuf,
}

impl BenchMount {
    fn spawn(exe: &Path, cold_store: &Path, sync_root: &Path, stop_file: PathBuf) -> Result<Self> {
        let _ = fs::remove_file(&stop_file);
        let workers = std::env::var("TIDECACHE_BENCH_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&w| w >= 1 && w <= 8)
            .unwrap_or(4);
        let child = Command::new(exe)
            .arg("mount")
            .arg("--cold-store")
            .arg(cold_store)
            .arg("--sync-root")
            .arg(sync_root)
            .arg("--workers")
            .arg(workers.to_string())
            .arg("--stop-file")
            .arg(&stop_file)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn mount for bench")?;
        thread::sleep(Duration::from_millis(800));
        Ok(Self { child, stop_file })
    }

    fn stop(mut self) -> Result<()> {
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
        bail!("bench mount did not stop gracefully");
    }
}

impl Drop for BenchMount {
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

fn ensure_safe_bench_path(path: &Path, label: &str) -> Result<()> {
    let s = path.to_string_lossy().to_lowercase();
    if !s.contains(".sandbox") && !s.contains(".tidecache_bench_sandbox") {
        bail!(
            "Safety guard: refusing {} outside sandbox directory: {}",
            label,
            path.display()
        );
    }
    Ok(())
}

pub fn run_bench(
    cold_sandbox: &Path,
    sync_root: &Path,
    size_mb: u64,
    keep_fixture: bool,
) -> Result<()> {
    ensure_safe_bench_path(cold_sandbox, "cold_sandbox")?;
    ensure_safe_bench_path(sync_root, "sync_root")?;
    let size_mb = size_mb.max(256);
    let file_size = size_mb * MIB;

    let fixture_rel = PathBuf::from("bench_pack").join(format!("bench_{}mb.pak", size_mb));
    let cold_file = cold_sandbox.join(&fixture_rel);
    let sync_file = sync_root.join(&fixture_rel);

    println!("=== TideCache Phase 3 Real-Disk Benchmark ===");
    println!("Cold Store : {}", cold_sandbox.display());
    println!("Hot Cache  : {}", sync_root.display());
    println!("Fixture    : {} ({} MiB, unbuffered creation)", fixture_rel.display(), size_mb);

    if !cold_file.exists() || fs::metadata(&cold_file)?.len() != file_size {
        let t0 = Instant::now();
        write_unbuffered_fixture(&cold_file, file_size)?;
        println!(
            "[Setup] Created unbuffered {} MiB fixture on Cold Store in {:.2}s (0 RAM cache pollution)",
            size_mb,
            t0.elapsed().as_secs_f64()
        );
    } else {
        println!("[Setup] Reusing existing {} MiB fixture on Cold Store", size_mb);
    }

    // Build deterministic non-overlapping workload ranges:
    // W1: 4K random reads (128 ops spread across 0..120 MiB using deterministic LCG, 64 KiB spaced)
    let mut rand4k_ranges = Vec::with_capacity(128);
    let mut rng: u64 = 0x9E3779B97F4A7C15;
    for _ in 0..128 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let slot = (rng >> 32) % 1920; // 1920 * 64 KiB = 120 MiB
        rand4k_ranges.push((slot * 64 * KIB, 4 * KIB as usize));
    }

    // W2: 1 MiB sequential stream (64 MiB at offset 128..192 MiB)
    let seq1m_ranges: Vec<(u64, usize)> = (0..64u64)
        .map(|i| (128 * MIB + i * MIB, MIB as usize))
        .collect();

    // W4: 4 KiB sequential stream (8 MiB = 2,048 ops at offset 120..128 MiB, mirroring game .wad 4K scans)
    let seq4k_ranges: Vec<(u64, usize)> = (0..2048u64)
        .map(|i| (120 * MIB + i * 4 * KIB, 4 * KIB as usize))
        .collect();

    // W3: 4-thread concurrent 64 KiB reads (4 x 32 ops = 8 MiB across 192..256 MiB)
    let mut conc_ranges: Vec<Vec<(u64, usize)>> = Vec::with_capacity(4);
    for t in 0..4u64 {
        let mut tr = Vec::with_capacity(32);
        for i in 0..32u64 {
            let off = (192 + t * 16) * MIB + ((i * 7) % 32) * 512 * KIB;
            tr.push((off, 64 * KIB as usize));
        }
        conc_ranges.push(tr);
    }

    // ---------------------------------------------------------
    // 1. Direct Cold Store (FILE_FLAG_NO_BUFFERING -> true HDD)
    // ---------------------------------------------------------
    println!("\n[1/3] Running Direct Cold Store baseline (FILE_FLAG_NO_BUFFERING)...");
    let d_4k = run_single_thread_workload(&cold_file, &rand4k_ranges, true)?;
    let d_s4k = run_single_thread_workload(&cold_file, &seq4k_ranges, true)?;
    let d_1m = run_single_thread_workload(&cold_file, &seq1m_ranges, true)?;
    let d_cc = run_concurrent_workload(&cold_file, &conc_ranges, true)?;

    // Prepare clean Sync Root on Hot SSD
    let _ = unregister_sync_root(sync_root);
    if sync_root.exists() {
        fs::remove_dir_all(sync_root)?;
    }
    fs::create_dir_all(sync_root)?;
    register_sync_root(sync_root)?;
    sync_placeholders(cold_sandbox, sync_root)?;

    let exe = std::env::current_exe()?;
    let stop_file = sync_root.with_file_name(".bench_mount.stop");
    let mount = BenchMount::spawn(&exe, cold_sandbox, sync_root, stop_file)?;

    let bench_res = (|| -> Result<()> {
        // ---------------------------------------------------------
        // 2. TideCache Cold Read (0 B -> partial hydration to NVMe)
        // ---------------------------------------------------------
        println!("\n[2/3] Running TideCache Cold Read (first-touch hydration from Cold Store)...");
        let c_4k = run_single_thread_workload(&sync_file, &rand4k_ranges, false)?;
        let phys_after_4k = get_compressed_file_size(&sync_file)?;
        let c_s4k = run_single_thread_workload(&sync_file, &seq4k_ranges, false)?;
        let phys_after_s4k = get_compressed_file_size(&sync_file)?;
        let c_1m = run_single_thread_workload(&sync_file, &seq1m_ranges, false)?;
        let phys_after_1m = get_compressed_file_size(&sync_file)?;
        let c_cc = run_concurrent_workload(&sync_file, &conc_ranges, false)?;
        let phys_after_cold = get_compressed_file_size(&sync_file)?;

        // ---------------------------------------------------------
        // 3. TideCache Hot Read (NVMe direct, FILE_FLAG_NO_BUFFERING)
        // ---------------------------------------------------------
        // Wait for any trailing Windows CcReadAhead background hydration from Cold to finish
        // so Hot timing measures pure NVMe without NTFS write-lock contention.
        let mut prev_phys = get_compressed_file_size(&sync_file)?;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(200));
            let cur_phys = get_compressed_file_size(&sync_file)?;
            if cur_phys == prev_phys {
                break;
            }
            prev_phys = cur_phys;
        }
        let phys_before_hot = prev_phys;
        println!("\n[3/3] Running TideCache Hot Read (hydrated NVMe, FILE_FLAG_NO_BUFFERING)...");
        let h_4k = run_single_thread_workload(&sync_file, &rand4k_ranges, true)?;
        let phys_h4k = get_compressed_file_size(&sync_file)?;
        let h_s4k = run_single_thread_workload(&sync_file, &seq4k_ranges, true)?;
        let phys_hs4k = get_compressed_file_size(&sync_file)?;
        let h_1m = run_single_thread_workload(&sync_file, &seq1m_ranges, true)?;
        let phys_h1m = get_compressed_file_size(&sync_file)?;
        let h_cc = run_concurrent_workload(&sync_file, &conc_ranges, true)?;
        let phys_after_hot = get_compressed_file_size(&sync_file)?;

        // Verify 100% byte-exact checksums across Direct / Cold / Hot
        if d_4k.checksum != c_4k.checksum || d_4k.checksum != h_4k.checksum {
            bail!("4K Random checksum mismatch! direct={:x} cold={:x} hot={:x}", d_4k.checksum, c_4k.checksum, h_4k.checksum);
        }
        if d_s4k.checksum != c_s4k.checksum || d_s4k.checksum != h_s4k.checksum {
            bail!("4K Seq checksum mismatch! direct={:x} cold={:x} hot={:x}", d_s4k.checksum, c_s4k.checksum, h_s4k.checksum);
        }
        if d_1m.checksum != c_1m.checksum || d_1m.checksum != h_1m.checksum {
            bail!("1M Seq checksum mismatch! direct={:x} cold={:x} hot={:x}", d_1m.checksum, c_1m.checksum, h_1m.checksum);
        }
        if d_cc.checksum != c_cc.checksum || d_cc.checksum != h_cc.checksum {
            bail!("4T Concurrent checksum mismatch! direct={:x} cold={:x} hot={:x}", d_cc.checksum, c_cc.checksum, h_cc.checksum);
        }

        let extra_hot_tbw = phys_after_hot.saturating_sub(phys_before_hot);
        println!(
            "[Diag] Hot phys deltas: 4K=+{} B | 4KSeq=+{} B | 1M=+{} B | 4T=+{} B",
            phys_h4k.saturating_sub(phys_before_hot),
            phys_hs4k.saturating_sub(phys_h4k),
            phys_h1m.saturating_sub(phys_hs4k),
            phys_after_hot.saturating_sub(phys_h1m),
        );

        println!("\n================ BENCHMARK SUMMARY ================");
        println!("Workload           | Mode            | Throughput  | IOPS      | P50 (ms) | P95 (ms)");
        println!("-------------------+-----------------+-------------+-----------+----------+---------");
        print_row("4K Random (128)", "Direct Cold", &d_4k);
        print_row("4K Random (128)", "TideCache Cold", &c_4k);
        print_row("4K Random (128)", "TideCache Hot", &h_4k);
        println!("-------------------+-----------------+-------------+-----------+----------+---------");
        print_row("4K Seq (8 MiB)", "Direct Cold", &d_s4k);
        print_row("4K Seq (8 MiB)", "TideCache Cold", &c_s4k);
        print_row("4K Seq (8 MiB)", "TideCache Hot", &h_s4k);
        println!("-------------------+-----------------+-------------+-----------+----------+---------");
        print_row("1M Seq (64 MiB)", "Direct Cold", &d_1m);
        print_row("1M Seq (64 MiB)", "TideCache Cold", &c_1m);
        print_row("1M Seq (64 MiB)", "TideCache Hot", &h_1m);
        println!("-------------------+-----------------+-------------+-----------+----------+---------");
        print_row("4T Mixed (8 MiB)", "Direct Cold", &d_cc);
        print_row("4T Mixed (8 MiB)", "TideCache Cold", &c_cc);
        print_row("4T Mixed (8 MiB)", "TideCache Hot", &h_cc);
        println!("===================================================");
        println!(
            "Speedup (Hot vs Direct): 4K Random={:.1}x IOPS ({:.1}x lower P50) | 4K Seq={:.1}x | 1M Seq={:.1}x | 4T Mixed={:.1}x",
            h_4k.iops() / d_4k.iops().max(1e-6),
            d_4k.p50_ms / h_4k.p50_ms.max(1e-6),
            h_s4k.mb_per_sec() / d_s4k.mb_per_sec().max(1e-6),
            h_1m.mb_per_sec() / d_1m.mb_per_sec().max(1e-6),
            h_cc.mb_per_sec() / d_cc.mb_per_sec().max(1e-6),
        );
        println!(
            "SSD Footprint: after_4k={:.2} MiB | after_4k_seq={:.2} MiB | after_1m={:.2} MiB | total_cold={:.2} MiB / {} MiB | extra_hot_tbw={} B",
            phys_after_4k as f64 / MIB as f64,
            phys_after_s4k as f64 / MIB as f64,
            phys_after_1m as f64 / MIB as f64,
            phys_after_cold as f64 / MIB as f64,
            size_mb,
            extra_hot_tbw,
        );
        println!("Integrity: 100% checksum match across Direct, Cold, and Hot (0 errors)");
        Ok(())
    })();

    let stop_res = mount.stop();
    let unreg_res = unregister_sync_root(sync_root);
    if sync_root.exists() {
        let _ = fs::remove_dir_all(sync_root);
    }
    if !keep_fixture && cold_sandbox.exists() {
        let _ = fs::remove_dir_all(cold_sandbox);
    }

    bench_res?;
    stop_res?;
    unreg_res?;
    println!("=== PHASE-3 BENCHMARK COMPLETE & CLEAN ===");
    Ok(())
}

fn print_row(workload: &str, mode: &str, m: &BenchMetric) {
    println!(
        "{:<18} | {:<15} | {:>8.1} MB/s | {:>9.0} | {:>8.3} | {:>7.3}",
        workload,
        mode,
        m.mb_per_sec(),
        m.iops(),
        m.p50_ms,
        m.p95_ms,
    );
}
