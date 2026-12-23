use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, safe_dehydrate_placeholder,
};
use crate::rules::{CachePolicy, RuleEngine};
use crate::writeback::DirtyTracker;

#[derive(Debug, Clone)]
pub struct EvictionConfig {
    pub max_cache_bytes: u64,
    pub high_watermark_pct: u8,
    pub low_watermark_pct: u8,
    pub min_residency_secs: u64,
}

impl EvictionConfig {
    pub fn is_enabled(&self) -> bool {
        self.max_cache_bytes > 0
    }

    pub fn high_bytes(&self) -> u64 {
        self.max_cache_bytes
            .saturating_mul(self.high_watermark_pct.clamp(1, 100) as u64)
            / 100
    }

    pub fn low_bytes(&self) -> u64 {
        let low_pct = self.low_watermark_pct.min(self.high_watermark_pct);
        self.max_cache_bytes.saturating_mul(low_pct as u64) / 100
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueTier {
    /// Newly admitted / one-hit-wonder / scan-pollution queue (evicted before Main)
    Small,
    /// Repeatedly accessed hot data queue
    Main,
}

#[derive(Debug, Clone)]
pub struct AccessEntry {
    pub tier: QueueTier,
    pub freq: u32,
    pub first_hydrated: Instant,
    pub last_access: Instant,
}

/// S3-FIFO access tracker with burst-coalescing cooldown so a single sequential
/// scan firing multiple FETCH_DATA callbacks stays in Small (freq=1).
pub struct AccessTracker {
    entries: Mutex<HashMap<String, AccessEntry>>,
    freq_cooldown: Duration,
}

impl AccessTracker {
    pub fn new(freq_cooldown_ms: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            freq_cooldown: Duration::from_millis(freq_cooldown_ms),
        }
    }

    pub fn normalize(rel: &str) -> String {
        rel.replace('/', "\\").trim_start_matches('\\').to_lowercase()
    }

    pub fn record_fetch(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        match guard.get_mut(&key) {
            None => {
                guard.insert(
                    key,
                    AccessEntry {
                        tier: QueueTier::Small,
                        freq: 1,
                        first_hydrated: now,
                        last_access: now,
                    },
                );
            }
            Some(entry) => {
                // Only increment frequency after cooldown to prevent a single
                // sequential scan burst from promoting one-hit files into Main.
                if now.duration_since(entry.last_access) >= self.freq_cooldown {
                    entry.freq = (entry.freq + 1).min(3);
                    if entry.tier == QueueTier::Small && entry.freq >= 2 {
                        entry.tier = QueueTier::Main;
                    }
                    entry.last_access = now;
                }
            }
        }
    }

    pub fn record_evicted(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        let mut guard = self.entries.lock().unwrap();
        guard.remove(&key);
    }

    pub fn snapshot(&self) -> HashMap<String, AccessEntry> {
        self.entries.lock().unwrap().clone()
    }
}

#[derive(Debug, Default, Clone)]
pub struct EvictionStats {
    pub triggered: bool,
    pub scanned_files: usize,
    pub total_physical_before: u64,
    pub total_physical_after: u64,
    pub evicted_files: usize,
    pub bytes_reclaimed: u64,
    pub skipped_pinned: usize,
    pub skipped_dirty: usize,
    pub skipped_residency: usize,
}

struct Candidate {
    path: PathBuf,
    rel: String,
    physical_bytes: u64,
    priority_bucket: u8, // 0 = NeverCache, 1 = Small (scan/one-hit), 2 = Main (hot)
    freq: u32,
    last_access: Instant,
}

/// Scan Sync Root real physical footprint (`GetCompressedFileSizeW`).
/// If above high watermark, evict coldest eligible InSync files in S3-FIFO priority
/// order down to low watermark, respecting Pin rules, dirty-file guards, and min residency.
pub fn run_eviction_cycle(
    sync_root: &Path,
    config: &EvictionConfig,
    tracker: &AccessTracker,
    dirty: &DirtyTracker,
    rules: &RuleEngine,
    verbose: bool,
) -> Result<EvictionStats> {
    let mut stats = EvictionStats::default();
    if !config.is_enabled() || !sync_root.exists() {
        return Ok(stats);
    }

    let mut hydrated: Vec<(PathBuf, String, u64)> = Vec::new();
    collect_physical_files(sync_root, sync_root, &mut hydrated, &mut stats.scanned_files)?;

    let total_before: u64 = hydrated.iter().map(|(_, _, sz)| *sz).sum();
    stats.total_physical_before = total_before;
    stats.total_physical_after = total_before;

    let high_bytes = config.high_bytes();
    let low_bytes = config.low_bytes();
    if total_before < high_bytes {
        return Ok(stats);
    }

    stats.triggered = true;
    let now = Instant::now();
    let min_residency = Duration::from_secs(config.min_residency_secs);
    let access_map = tracker.snapshot();

    let mut candidates: Vec<Candidate> = Vec::new();
    for (path, rel, phys) in hydrated {
        let policy = rules.evaluate(&rel);
        if policy == CachePolicy::Pin {
            stats.skipped_pinned += 1;
            continue;
        }
        if dirty.is_dirty(&rel) || !is_placeholder_in_sync(&path).unwrap_or(false) {
            stats.skipped_dirty += 1;
            continue;
        }

        let norm = AccessTracker::normalize(&rel);
        let (tier, freq, first_hydrated, last_access) = match access_map.get(&norm) {
            Some(e) => (e.tier, e.freq, e.first_hydrated, e.last_access),
            None => (
                QueueTier::Small,
                0,
                now.checked_sub(Duration::from_secs(86_400)).unwrap_or(now),
                now.checked_sub(Duration::from_secs(86_400)).unwrap_or(now),
            ),
        };

        // NeverCache bypasses min_residency; normal files respect min_residency to prevent TBW thrashing
        if policy != CachePolicy::NeverCache && now.duration_since(first_hydrated) < min_residency {
            stats.skipped_residency += 1;
            continue;
        }

        let priority_bucket = match (policy, tier) {
            (CachePolicy::NeverCache, _) => 0,
            (_, QueueTier::Small) => 1,
            (_, QueueTier::Main) => 2,
        };

        candidates.push(Candidate {
            path,
            rel,
            physical_bytes: phys,
            priority_bucket,
            freq,
            last_access,
        });
    }

    // S3-FIFO order: NeverCache (0) -> Small / one-hit (1) -> Main / hot (2);
    // within each tier: lowest frequency first, then oldest access first.
    candidates.sort_by(|a, b| {
        a.priority_bucket
            .cmp(&b.priority_bucket)
            .then_with(|| a.freq.cmp(&b.freq))
            .then_with(|| a.last_access.cmp(&b.last_access))
    });

    let mut current_physical = total_before;
    for cand in candidates {
        if current_physical <= low_bytes {
            break;
        }
        match safe_dehydrate_placeholder(&cand.path, 0, -1, Some(&cand.rel), Some(dirty)) {
            Ok(()) => {
                let after = get_compressed_file_size(&cand.path).unwrap_or(0);
                let freed = cand.physical_bytes.saturating_sub(after);
                current_physical = current_physical.saturating_sub(freed);
                stats.evicted_files += 1;
                stats.bytes_reclaimed += freed;
                tracker.record_evicted(&cand.rel);
                if verbose {
                    eprintln!(
                        "[TideCache][EVICT] dehydrated {} (bucket={}, freq={}, freed={} B)",
                        cand.rel, cand.priority_bucket, cand.freq, freed
                    );
                }
            }
            Err(err) => {
                if verbose {
                    eprintln!("[TideCache][EVICT][SKIP] {}: {err:#}", cand.rel);
                }
            }
        }
    }

    stats.total_physical_after = current_physical;
    Ok(stats)
}

fn collect_physical_files(
    sync_root: &Path,
    cur: &Path,
    out: &mut Vec<(PathBuf, String, u64)>,
    scanned: &mut usize,
) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_physical_files(sync_root, &path, out, scanned)?;
        } else if meta.is_file() {
            *scanned += 1;
            let phys = get_compressed_file_size(&path).unwrap_or(0);
            if phys > 0 {
                let rel = path
                    .strip_prefix(sync_root)?
                    .to_string_lossy()
                    .replace('/', "\\");
                out.push((path, rel, phys));
            }
        }
    }
    Ok(())
}
