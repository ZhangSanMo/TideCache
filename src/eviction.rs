use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, query_allocated_ranges,
    safe_dehydrate_placeholder,
};
use crate::writeback::DirtyTracker;

/// Region granularity for partial dehydration of large files (16 MiB, 4 KiB & 64 KiB aligned).
pub const REGION_SIZE: u64 = 16 * 1024 * 1024;
/// Files >= 64 MiB use region-level heat tracking and partial dehydration to avoid
/// evicting hot chunks alongside cold chunks inside huge .pak/.iso archives.
pub const REGION_MIN_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Skip NTFS MFT-resident tiny files (< 4 KiB) from eviction loops: they occupy zero
/// external clusters and cannot be reclaimed to 0 B by CfDehydratePlaceholder.
pub const MIN_EVICTABLE_FILE_BYTES: u64 = 4096;
const MAX_GHOST_ENTRIES: usize = 4096;

#[derive(Debug, Clone)]
pub struct EvictionConfig {
    pub max_cache_bytes: u64,
    pub high_watermark_pct: u8,
    pub low_watermark_pct: u8,
    pub min_residency_secs: u64,
    /// Emergency watermark (%) for critical space pressure.
    pub emergency_watermark_pct: u8,
}

/// Query free and total bytes of the physical volume backing `path` via Win32 `GetDiskFreeSpaceExW`.
pub fn query_volume_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
        .is_ok()
    };
    if ok && total_bytes > 0 {
        Some((free_avail, total_bytes))
    } else {
        None
    }
}

/// Pure threshold helper for `is_volume_critically_low`:
/// - Volumes >= 20 GiB: critical when free < max(5% of total, 10 GiB).
/// - Smaller dedicated cache partitions / VHDX volumes (< 20 GiB): critical when free < 5% of total.
pub fn is_space_critically_low(free: u64, total: u64) -> bool {
    const LARGE_VOLUME_BYTES: u64 = 20 * 1024 * 1024 * 1024;
    const MIN_FREE_FLOOR_BYTES: u64 = 10 * 1024 * 1024 * 1024;
    if total == 0 {
        return false;
    }
    let threshold = if total >= LARGE_VOLUME_BYTES {
        (total / 20).max(MIN_FREE_FLOOR_BYTES)
    } else {
        (total / 20).max(1)
    };
    free < threshold
}

/// Returns true if the physical SSD volume is critically low on free space
/// (< 5% of total volume, or < 10 GiB on volumes >= 20 GiB).
pub fn is_volume_critically_low(path: &Path) -> bool {
    let Some((free, total)) = query_volume_space(path) else {
        return false;
    };
    is_space_critically_low(free, total)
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

    pub fn emergency_bytes(&self) -> u64 {
        let pct = self.emergency_watermark_pct.max(self.high_watermark_pct).clamp(1, 100);
        self.max_cache_bytes.saturating_mul(pct as u64) / 100
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueTier {
    /// Newly admitted / one-hit-wonder / scan-pollution queue (evicted before Main)
    Small,
    /// Repeatedly accessed hot data queue
    Main,
}

impl QueueTier {
    fn as_char(self) -> char {
        match self {
            QueueTier::Small => 'S',
            QueueTier::Main => 'M',
        }
    }

    fn from_char(c: &str) -> Self {
        match c {
            "M" => QueueTier::Main,
            _ => QueueTier::Small,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegionEntry {
    pub tier: QueueTier,
    pub freq: u32,
    pub first_hydrated: Instant,
    pub last_access: Instant,
}

#[derive(Debug, Clone)]
pub struct AccessEntry {
    pub rel_orig: String,
    pub tier: QueueTier,
    pub freq: u32,
    pub first_hydrated: Instant,
    pub last_access: Instant,
    pub file_size: u64,
    pub regions: HashMap<u64, RegionEntry>,
}

struct TrackerInner {
    entries: HashMap<String, AccessEntry>,
    /// Bounded S3-FIFO Ghost queue for recently evicted Small/Main keys (metadata-only).
    /// Re-accessing a ghost key promotes it directly to Main instead of thrashing in Small.
    ghost_order: VecDeque<String>,
    ghost_set: HashSet<String>,
}

/// S3-FIFO access tracker with:
/// - Burst-coalescing cooldown (keeps one-hit sequential scans in Small)
/// - Bounded Ghost queue (promotes re-accessed evicted items straight to Main)
/// - Region-level heat tracking (16 MiB regions for files >= 64 MiB)
/// - HDD-side persistence to eliminate post-reboot cache amnesia
pub struct AccessTracker {
    inner: Mutex<TrackerInner>,
    freq_cooldown: Duration,
    pub ghost_hits: AtomicU64,
    pub rehydration_churn: AtomicU64,
}

impl AccessTracker {
    pub fn new(freq_cooldown_ms: u64) -> Self {
        Self {
            inner: Mutex::new(TrackerInner {
                entries: HashMap::new(),
                ghost_order: VecDeque::new(),
                ghost_set: HashSet::new(),
            }),
            freq_cooldown: Duration::from_millis(freq_cooldown_ms),
            ghost_hits: AtomicU64::new(0),
            rehydration_churn: AtomicU64::new(0),
        }
    }

    pub fn normalize(rel: &str) -> String {
        rel.replace('/', "\\").trim_start_matches('\\').to_lowercase()
    }

    fn ghost_region_key(norm_rel: &str, region_idx: u64) -> String {
        format!("{}#r{}", norm_rel, region_idx)
    }

    fn push_ghost(inner: &mut TrackerInner, key: String) {
        if inner.ghost_set.contains(&key) {
            return;
        }
        while inner.ghost_order.len() >= MAX_GHOST_ENTRIES {
            if let Some(old) = inner.ghost_order.pop_front() {
                inner.ghost_set.remove(&old);
            }
        }
        inner.ghost_set.insert(key.clone());
        inner.ghost_order.push_back(key);
    }

    fn take_ghost(inner: &mut TrackerInner, key: &str) -> bool {
        if inner.ghost_set.remove(key) {
            inner.ghost_order.retain(|k| k != key);
            true
        } else {
            false
        }
    }

    #[allow(dead_code)]
    pub fn record_fetch(&self, rel_path: &str) {
        self.record_fetch_range(rel_path, 0, 0, 0);
    }

    pub fn record_fetch_range(&self, rel_path: &str, offset: u64, len: u64, file_size: u64) {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let was_ghost = if !inner.entries.contains_key(&key) {
            Self::take_ghost(&mut inner, &key)
        } else {
            false
        };

        if was_ghost {
            self.ghost_hits.fetch_add(1, Ordering::Relaxed);
            self.rehydration_churn.fetch_add(1, Ordering::Relaxed);
        }

        let mut is_new = false;
        let entry = inner.entries.entry(key.clone()).or_insert_with(|| {
            is_new = true;
            let (tier, freq) = if was_ghost {
                (QueueTier::Main, 2)
            } else {
                (QueueTier::Small, 1)
            };
            AccessEntry {
                rel_orig: rel_path.replace('/', "\\"),
                tier,
                freq,
                first_hydrated: now,
                last_access: now,
                file_size,
                regions: HashMap::new(),
            }
        });

        if file_size > 0 {
            entry.file_size = file_size;
        }

        // Idle-gap promotion: only treat a callback as a distinct revisit when the file
        // has been quiet for at least `freq_cooldown`. Always refresh `last_access` on
        // every callback so a single continuous slow read never self-promotes to Main.
        if !is_new {
            if now.duration_since(entry.last_access) >= self.freq_cooldown {
                entry.freq = (entry.freq + 1).min(3);
                if entry.tier == QueueTier::Small && entry.freq >= 2 {
                    entry.tier = QueueTier::Main;
                }
            }
            entry.last_access = now;
        }

        // Track 16 MiB regions for large files (>= 64 MiB)
        if file_size >= REGION_MIN_FILE_BYTES && len > 0 {
            let start_reg = offset / REGION_SIZE;
            let end_reg = offset.saturating_add(len).saturating_sub(1) / REGION_SIZE;
            let mut reg_ghosts = Vec::new();
            for r in start_reg..=end_reg {
                let rkey = Self::ghost_region_key(&key, r);
                if inner.ghost_set.contains(&rkey) {
                    reg_ghosts.push((r, rkey));
                }
            }
            for (_, rkey) in &reg_ghosts {
                Self::take_ghost(&mut inner, rkey);
                self.ghost_hits.fetch_add(1, Ordering::Relaxed);
                self.rehydration_churn.fetch_add(1, Ordering::Relaxed);
            }
            let entry = inner.entries.get_mut(&key).unwrap();
            for r in start_reg..=end_reg {
                let r_was_ghost = reg_ghosts.iter().any(|(idx, _)| *idx == r);
                match entry.regions.get_mut(&r) {
                    None => {
                        let (tier, freq) = if r_was_ghost {
                            (QueueTier::Main, 2)
                        } else {
                            (QueueTier::Small, 1)
                        };
                        entry.regions.insert(
                            r,
                            RegionEntry {
                                tier,
                                freq,
                                first_hydrated: now,
                                last_access: now,
                            },
                        );
                    }
                    Some(re) => {
                        if now.duration_since(re.last_access) >= self.freq_cooldown {
                            re.freq = (re.freq + 1).min(3);
                            if re.tier == QueueTier::Small && re.freq >= 2 {
                                re.tier = QueueTier::Main;
                            }
                        }
                        re.last_access = now;
                    }
                }
            }
        }
    }

    pub fn record_evicted(&self, rel_path: &str, add_to_ghost: bool) {
        let key = Self::normalize(rel_path);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.remove(&key);
        if add_to_ghost && !key.is_empty() {
            Self::push_ghost(&mut inner, key);
        }
    }

    /// Remove a deleted file (or directory prefix) from heat tracking without adding to Ghost.
    pub fn remove(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.remove(&key);
    }

    pub fn record_region_evicted(&self, rel_path: &str, region_idx: u64, add_to_ghost: bool) {
        let key = Self::normalize(rel_path);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let remove_entry = if let Some(entry) = inner.entries.get_mut(&key) {
            entry.regions.remove(&region_idx);
            // Keep file-level `Main` tier history even when its last tracked region is evicted
            // so remaining/re-accessed regions preserve file-level warmth.
            entry.regions.is_empty() && entry.tier == QueueTier::Small
        } else {
            false
        };
        if remove_entry {
            inner.entries.remove(&key);
        }
        if add_to_ghost && !key.is_empty() {
            let rkey = Self::ghost_region_key(&key, region_idx);
            Self::push_ghost(&mut inner, rkey);
        }
    }

    /// Record an active-handle signal (e.g. `ERROR_SHARING_VIOLATION` during eviction):
    /// a file or region currently open by an application is proven hot, even without a
    /// CFAPI cache miss. Refreshes `last_access` and promotes `Small -> Main`.
    pub fn record_active_hit(&self, rel_path: &str, region_idx: Option<u64>) {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.entries.entry(key).or_insert_with(|| AccessEntry {
            rel_orig: rel_path.replace('/', "\\"),
            tier: QueueTier::Main,
            freq: 2,
            first_hydrated: now,
            last_access: now,
            file_size: 0,
            regions: HashMap::new(),
        });
        entry.last_access = now;
        entry.freq = entry.freq.saturating_add(1).min(3);
        if entry.tier == QueueTier::Small && entry.freq >= 2 {
            entry.tier = QueueTier::Main;
        }
        if let Some(ridx) = region_idx {
            if let Some(re) = entry.regions.get_mut(&ridx) {
                re.last_access = now;
                re.freq = re.freq.saturating_add(1).min(3);
                if re.tier == QueueTier::Small && re.freq >= 2 {
                    re.tier = QueueTier::Main;
                }
            }
        }
    }

    pub fn snapshot(&self) -> HashMap<String, AccessEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .clone()
    }

    pub fn serialize_state(&self) -> String {
        let now = Instant::now();
        let mut out = String::from("version=1\n");
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for entry in inner.entries.values() {
            let first_age = now.duration_since(entry.first_hydrated).as_secs();
            let last_age = now.duration_since(entry.last_access).as_secs();
            out.push_str(&format!(
                "E|{}|{}|{}|{}|{}|{}\n",
                entry.tier.as_char(),
                entry.freq,
                first_age,
                last_age,
                entry.file_size,
                entry.rel_orig
            ));
            for (ridx, re) in &entry.regions {
                let r_first = now.duration_since(re.first_hydrated).as_secs();
                let r_last = now.duration_since(re.last_access).as_secs();
                out.push_str(&format!(
                    "R|{}|{}|{}|{}|{}|{}\n",
                    ridx,
                    re.tier.as_char(),
                    re.freq,
                    r_first,
                    r_last,
                    entry.rel_orig
                ));
            }
        }
        for g in &inner.ghost_order {
            out.push_str(&format!("G|{}\n", g));
        }
        out
    }

    pub fn deserialize_state(&self, text: &str) -> usize {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut loaded = 0usize;

        for line in text.lines() {
            let parts: Vec<&str> = line.splitn(7, '|').collect();
            match parts.first().copied() {
                Some("E") if parts.len() == 7 => {
                    let tier = QueueTier::from_char(parts[1]);
                    let freq = parts[2].parse::<u32>().unwrap_or(1);
                    let first_age = parts[3].parse::<u64>().unwrap_or(0);
                    let last_age = parts[4].parse::<u64>().unwrap_or(0);
                    let file_size = parts[5].parse::<u64>().unwrap_or(0);
                    let rel_orig = parts[6].to_string();
                    let key = Self::normalize(&rel_orig);
                    if !key.is_empty() {
                        inner.entries.insert(
                            key,
                            AccessEntry {
                                rel_orig,
                                tier,
                                freq,
                                first_hydrated: now
                                    .checked_sub(Duration::from_secs(first_age))
                                    .unwrap_or(now),
                                last_access: now
                                    .checked_sub(Duration::from_secs(last_age))
                                    .unwrap_or(now),
                                file_size,
                                regions: HashMap::new(),
                            },
                        );
                        loaded += 1;
                    }
                }
                Some("R") if parts.len() == 7 => {
                    if let Ok(ridx) = parts[1].parse::<u64>() {
                        let tier = QueueTier::from_char(parts[2]);
                        let freq = parts[3].parse::<u32>().unwrap_or(1);
                        let first_age = parts[4].parse::<u64>().unwrap_or(0);
                        let last_age = parts[5].parse::<u64>().unwrap_or(0);
                        let key = Self::normalize(parts[6]);
                        if let Some(entry) = inner.entries.get_mut(&key) {
                            entry.regions.insert(
                                ridx,
                                RegionEntry {
                                    tier,
                                    freq,
                                    first_hydrated: now
                                        .checked_sub(Duration::from_secs(first_age))
                                        .unwrap_or(now),
                                    last_access: now
                                        .checked_sub(Duration::from_secs(last_age))
                                        .unwrap_or(now),
                                },
                            );
                        }
                    }
                }
                Some("G") if parts.len() >= 2 => {
                    let gkey = parts[1..].join("|");
                    if !gkey.is_empty() {
                        Self::push_ghost(&mut inner, gkey);
                    }
                }
                _ => {}
            }
        }
        loaded
    }

    /// Persist heat metadata & ghost queue atomically (defaults to
    /// `%LOCALAPPDATA%\TideCache\state\heat_<guid>.state` when file logging is enabled;
    /// if overridden to HDD, place it outside `cold_store` so reconcile ignores it).
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        let out = self.serialize_state();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, &out).is_ok() {
            fs::rename(&tmp, path)?;
        } else {
            fs::write(path, out)?;
        }
        Ok(())
    }

    /// Restore heat metadata & ghost queue on startup to eliminate post-reboot cache amnesia.
    pub fn load_from_file(&self, path: &Path) -> usize {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return 0,
        };
        self.deserialize_state(&text)
    }
}

#[derive(Debug, Default, Clone)]
pub struct EvictionStats {
    pub triggered: bool,
    pub scanned_files: usize,
    pub total_physical_before: u64,
    pub total_physical_after: u64,
    pub evicted_files: usize,
    pub region_evicted: usize,
    pub bytes_reclaimed: u64,
    pub skipped_dirty: usize,
    pub skipped_residency: usize,
    pub skipped_small_resident: usize,
    pub active_boosts: usize,
}

fn is_sharing_violation_anyhow(err: &anyhow::Error) -> bool {
    if let Some(ioe) = err.downcast_ref::<std::io::Error>() {
        if matches!(ioe.raw_os_error(), Some(32) | Some(33)) {
            return true;
        }
    }
    if let Some(we) = err.downcast_ref::<windows::core::Error>() {
        let code = we.code().0 as u32;
        if code == 0x8007_0020 || code == 0x8007_0021 {
            return true;
        }
    }
    false
}

struct Candidate {
    path: PathBuf,
    rel: String,
    offset: i64,
    length: i64,
    region_idx: Option<u64>,
    priority_bucket: u8, // 1 = Small (scan/one-hit), 2 = Main (hot)
    freq: u32,
    last_access: Instant,
}

/// Run watermark S3-FIFO eviction with region-level partial dehydration for large files
/// (>= 64 MiB) and physical SSD free-space safety guard.
pub fn run_eviction_cycle(
    sync_root: &Path,
    config: &EvictionConfig,
    tracker: &AccessTracker,
    dirty: &DirtyTracker,
    verbose: bool,
) -> Result<EvictionStats> {
    run_eviction_cycle_cancellable(sync_root, config, tracker, dirty, verbose, None)
}

pub fn should_use_partial_region_eviction(
    logical_size: u64,
    has_tracked_regions: bool,
    is_whole_only: bool,
) -> bool {
    !is_whole_only && logical_size >= REGION_MIN_FILE_BYTES && has_tracked_regions
}

pub fn run_eviction_cycle_cancellable(
    sync_root: &Path,
    config: &EvictionConfig,
    tracker: &AccessTracker,
    dirty: &DirtyTracker,
    verbose: bool,
    stop_flag: Option<&AtomicBool>,
) -> Result<EvictionStats> {
    run_eviction_cycle_with_whole_only(sync_root, config, tracker, dirty, verbose, stop_flag, None)
}

pub fn run_eviction_cycle_with_whole_only(
    sync_root: &Path,
    config: &EvictionConfig,
    tracker: &AccessTracker,
    dirty: &DirtyTracker,
    _verbose: bool,
    stop_flag: Option<&AtomicBool>,
    whole_only_check: Option<&dyn Fn(&str) -> bool>,
) -> Result<EvictionStats> {
    let mut stats = EvictionStats::default();
    if !sync_root.exists() {
        return Ok(stats);
    }

    let now = Instant::now();

    let disk_low_emergency = is_volume_critically_low(sync_root);
    if !config.is_enabled() && !disk_low_emergency {
        return Ok(stats);
    }

    let mut hydrated: Vec<(PathBuf, String, u64, u64, Option<std::time::SystemTime>)> = Vec::new();
    collect_physical_files(
        sync_root,
        sync_root,
        &mut hydrated,
        &mut stats.scanned_files,
        stop_flag,
    );
    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
        return Ok(stats);
    }

    let total_before: u64 = hydrated.iter().map(|(_, _, phys, _, _)| *phys).sum();
    stats.total_physical_before = total_before;
    stats.total_physical_after = total_before;

    let high_bytes = config.high_bytes();
    let low_bytes = if disk_low_emergency {
        crate::tc_warn!(
            "EVICT",
            "SSD physical volume free space critically low (<5% or <10 GiB): forcing emergency reclamation"
        );
        if config.is_enabled() {
            config.low_bytes().min(total_before / 2)
        } else {
            total_before / 2
        }
    } else {
        config.low_bytes()
    };
    if !disk_low_emergency && total_before < high_bytes {
        return Ok(stats);
    }

    stats.triggered = true;

    let min_residency = Duration::from_secs(config.min_residency_secs);

    let access_map = tracker.snapshot();
    let mut live_phys_by_path: HashMap<PathBuf, u64> = HashMap::new();
    let mut large_fallback_candidates: Vec<(PathBuf, String, u64)> = Vec::new();
    let mut candidates: Vec<Candidate> = Vec::new();

    for (path, rel, phys, logical_size, fs_time) in hydrated {
        live_phys_by_path.insert(path.clone(), phys);

        // Skip MFT-resident tiny files (< 4 KiB): dehydrating them reclaims 0 clusters
        if logical_size < MIN_EVICTABLE_FILE_BYTES {
            stats.skipped_small_resident += 1;
            continue;
        }

        if dirty.is_dirty(&rel) || !is_placeholder_in_sync(&path).unwrap_or(false) {
            stats.skipped_dirty += 1;
            continue;
        }

        let norm = AccessTracker::normalize(&rel);
        let tracked = access_map.get(&norm);
        let is_whole_only = whole_only_check.map(|f| f(&rel)).unwrap_or(false);

        if should_use_partial_region_eviction(
            logical_size,
            tracked.map(|e| !e.regions.is_empty()).unwrap_or(false),
            is_whole_only,
        ) {
            if let Some(entry) = tracked {
                if !entry.regions.is_empty() {
                    large_fallback_candidates.push((path.clone(), rel.clone(), logical_size));
                    for (&ridx, re) in &entry.regions {
                        if !disk_low_emergency && now.duration_since(re.first_hydrated) < min_residency {
                            stats.skipped_residency += 1;
                            continue;
                        }
                        let reg_off = ridx.saturating_mul(REGION_SIZE);
                        if reg_off >= logical_size {
                            continue;
                        }
                        let reg_len = if reg_off.saturating_add(REGION_SIZE) >= logical_size {
                            -1i64
                        } else {
                            REGION_SIZE as i64
                        };
                        let bucket = match re.tier {
                            QueueTier::Small => 1,
                            QueueTier::Main => 2,
                        };
                        candidates.push(Candidate {
                            path: path.clone(),
                            rel: rel.clone(),
                            offset: reg_off as i64,
                            length: reg_len,
                            region_idx: Some(ridx),
                            priority_bucket: bucket,
                            freq: re.freq,
                            last_access: re.last_access,
                        });
                    }
                    continue;
                }
            }
        }

        let (tier, freq, first_hydrated, last_access) = match tracked {
            Some(e) => (e.tier, e.freq, e.first_hydrated, e.last_access),
            None => (
                QueueTier::Small,
                0,
                now.checked_sub(Duration::from_secs(86_400)).unwrap_or(now),
                untracked_sort_last_access(now, fs_time),
            ),
        };

        if !disk_low_emergency && now.duration_since(first_hydrated) < min_residency {
            stats.skipped_residency += 1;
            continue;
        }

        let priority_bucket = match tier {
            QueueTier::Small => 1,
            QueueTier::Main => 2,
        };

        candidates.push(Candidate {
            path,
            rel,
            offset: 0,
            length: -1,
            region_idx: None,
            priority_bucket,
            freq,
            last_access,
        });
    }

    sort_eviction_candidates(&mut candidates);

    let mut current_physical = total_before;
    for cand in candidates {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            break;
        }
        if current_physical <= low_bytes {
            break;
        }
        let before_file_phys = *live_phys_by_path.get(&cand.path).unwrap_or(&0);
        if before_file_phys == 0 {
            continue;
        }
        match safe_dehydrate_placeholder(
            &cand.path,
            cand.offset,
            cand.length,
            Some(&cand.rel),
            Some(dirty),
        ) {
            Ok(()) => {
                let after = get_compressed_file_size(&cand.path).unwrap_or(0);
                let freed = before_file_phys.saturating_sub(after);
                live_phys_by_path.insert(cand.path.clone(), after);
                current_physical = current_physical.saturating_sub(freed);
                stats.bytes_reclaimed += freed;

                if let Some(ridx) = cand.region_idx {
                    stats.region_evicted += 1;
                    tracker.record_region_evicted(&cand.rel, ridx, true);
                    crate::tc_debug!(
                        "EVICT",
                        "REGION dehydrated {} region={} (off={}, bucket={}, freq={}, freed={} B)",
                        cand.rel,
                        ridx,
                        cand.offset,
                        cand.priority_bucket,
                        cand.freq,
                        freed
                    );
                } else {
                    stats.evicted_files += 1;
                    tracker.record_evicted(&cand.rel, true);
                    crate::tc_debug!(
                        "EVICT",
                        "dehydrated {} (bucket={}, freq={}, freed={} B)",
                        cand.rel,
                        cand.priority_bucket,
                        cand.freq,
                        freed
                    );
                }
            }
            Err(err) => {
                if is_sharing_violation_anyhow(&err) {
                    // Actively held open by an app -> proven hot signal!
                    tracker.record_active_hit(&cand.rel, cand.region_idx);
                    stats.active_boosts += 1;
                    crate::tc_debug!("EVICT", "active boost (in-use) {}: {err:#}", cand.rel);
                } else {
                    crate::tc_debug!("EVICT", "skip {}: {err:#}", cand.rel);
                }
            }
        }
    }

    // Untracked-region fallback: if we are still above low_bytes after tracked eviction,
    // reclaim orphaned hydrated extents (> 4 MiB on SSD) on large files:
    // - If `entry.regions` is now empty, dehydrate the whole file.
    // - If `entry.regions` still holds hot/protected regions, query NTFS allocated extents
    //   via `FSCTL_QUERY_ALLOCATED_RANGES` and dehydrate ONLY the untracked orphan ranges
    //   so hot regions stay untouched while pre-existing orphaned extents are reclaimed.
    const FALLBACK_MIN_ORPHAN_BYTES: u64 = 4 * 1024 * 1024;
    if current_physical > low_bytes && !large_fallback_candidates.is_empty() {
        let post_map = tracker.snapshot();
        for (path, rel, logical_size) in large_fallback_candidates {
            if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
                break;
            }
            if current_physical <= low_bytes {
                break;
            }
            let before_file_phys = *live_phys_by_path.get(&path).unwrap_or(&0);
            if before_file_phys <= FALLBACK_MIN_ORPHAN_BYTES {
                continue;
            }
            if dirty.is_dirty(&rel) || !is_placeholder_in_sync(&path).unwrap_or(false) {
                continue;
            }
            let norm = AccessTracker::normalize(&rel);
            let tracked_regions: HashSet<u64> = post_map
                .get(&norm)
                .map(|e| e.regions.keys().copied().collect())
                .unwrap_or_default();

            if tracked_regions.is_empty() {
                match safe_dehydrate_placeholder(&path, 0, -1, Some(&rel), Some(dirty)) {
                    Ok(()) => {
                        let after = get_compressed_file_size(&path).unwrap_or(0);
                        let freed = before_file_phys.saturating_sub(after);
                        live_phys_by_path.insert(path, after);
                        current_physical = current_physical.saturating_sub(freed);
                        stats.bytes_reclaimed += freed;
                        stats.evicted_files += 1;
                        tracker.record_evicted(&rel, true);
                        crate::tc_debug!(
                            "EVICT",
                            "FALLBACK dehydrated orphaned extents {} (freed={} B)",
                            rel,
                            freed
                        );
                    }
                    Err(err) => {
                        if is_sharing_violation_anyhow(&err) {
                            tracker.record_active_hit(&rel, None);
                            stats.active_boosts += 1;
                        } else {
                            crate::tc_debug!("EVICT", "fallback skip {}: {err:#}", rel);
                        }
                    }
                }
            } else if let Ok(allocated) = query_allocated_ranges(&path, logical_size) {
                let orphans =
                    compute_untracked_orphan_ranges(&allocated, &tracked_regions, REGION_SIZE);
                let orphan_total: u64 = orphans.iter().map(|(_, l)| *l).sum();
                if orphan_total <= FALLBACK_MIN_ORPHAN_BYTES {
                    continue;
                }
                let mut cur_file_phys = before_file_phys;
                for (off, len) in orphans {
                    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false)
                        || current_physical <= low_bytes
                    {
                        break;
                    }
                    match safe_dehydrate_placeholder(
                        &path,
                        off as i64,
                        len as i64,
                        Some(&rel),
                        Some(dirty),
                    ) {
                        Ok(()) => {
                            let after = get_compressed_file_size(&path).unwrap_or(cur_file_phys);
                            let freed = cur_file_phys.saturating_sub(after);
                            cur_file_phys = after;
                            live_phys_by_path.insert(path.clone(), after);
                            current_physical = current_physical.saturating_sub(freed);
                            stats.bytes_reclaimed += freed;
                            stats.region_evicted += 1;
                            crate::tc_debug!(
                                "EVICT",
                                "FALLBACK dehydrated orphan range {} [{},+{}) (freed={} B)",
                                rel,
                                off,
                                len,
                                freed
                            );
                        }
                        Err(err) => {
                            if is_sharing_violation_anyhow(&err) {
                                tracker.record_active_hit(&rel, None);
                                stats.active_boosts += 1;
                                break;
                            }
                            crate::tc_debug!(
                                "EVICT",
                                "fallback orphan range skip {} [{},+{}): {err:#}",
                                rel,
                                off,
                                len
                            );
                        }
                    }
                }
            }
        }
    }

    stats.total_physical_after = current_physical;
    Ok(stats)
}

fn sort_eviction_candidates(candidates: &mut [Candidate]) {
    candidates.sort_by(|a, b| {
        a.priority_bucket
            .cmp(&b.priority_bucket)
            .then_with(|| a.freq.cmp(&b.freq))
            .then_with(|| a.last_access.cmp(&b.last_access))
    });
}

/// Map an untracked file's OS timestamp (`accessed` with `modified` fallback) into a
/// monotonic-comparable `Instant` for oldest-first tie-breaking without relying on
/// arbitrary `read_dir` order. Always caps age to at least `86_400s` (24h) when missing
/// or unparseable, and never prevents eviction if NTFS last-access tracking is stale.
fn untracked_sort_last_access(now: Instant, fs_time: Option<std::time::SystemTime>) -> Instant {
    let fallback = now.checked_sub(Duration::from_secs(86_400)).unwrap_or(now);
    let Some(ft) = fs_time else {
        return fallback;
    };
    let sys_now = std::time::SystemTime::now();
    let age = sys_now
        .duration_since(ft)
        .unwrap_or(Duration::ZERO)
        .min(Duration::from_secs(365 * 86_400));
    now.checked_sub(age).unwrap_or(now)
}

/// Fault-tolerant recursive physical size collector: skips symlinks/junctions and any
/// single locked/inaccessible file so one busy handle never blocks global eviction.
fn collect_physical_files(
    sync_root: &Path,
    cur: &Path,
    out: &mut Vec<(PathBuf, String, u64, u64, Option<std::time::SystemTime>)>,
    scanned: &mut usize,
    stop_flag: Option<&AtomicBool>,
) {
    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
        return;
    }
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    for entry in rd.flatten() {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            return;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_physical_files(sync_root, &path, out, scanned, stop_flag);
        } else if ft.is_file() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            *scanned += 1;
            let phys = get_compressed_file_size(&path).unwrap_or(0);
            if phys > 0 {
                if let Ok(rel_path) = path.strip_prefix(sync_root) {
                    let rel = rel_path.to_string_lossy().replace('/', "\\");
                    let fs_time = meta.accessed().or_else(|_| meta.modified()).ok();
                    out.push((path, rel, phys, meta.len(), fs_time));
                }
            }
        }
    }
}

/// Subtract tracked `region_size` windows from physically allocated `(offset, len)` ranges,
/// returning only the untracked orphan sub-ranges safe to dehydrate without touching hot regions.
fn compute_untracked_orphan_ranges(
    allocated: &[(u64, u64)],
    tracked_regions: &HashSet<u64>,
    region_size: u64,
) -> Vec<(u64, u64)> {
    if region_size == 0 || allocated.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(u64, u64)> = Vec::new();
    for &(alloc_off, alloc_len) in allocated {
        if alloc_len == 0 {
            continue;
        }
        let alloc_end = alloc_off.saturating_add(alloc_len);
        let mut cursor = alloc_off;
        while cursor < alloc_end {
            let ridx = cursor / region_size;
            let region_end = ridx.saturating_add(1).saturating_mul(region_size);
            let seg_end = alloc_end.min(region_end);
            if !tracked_regions.contains(&ridx) && seg_end > cursor {
                // Coalesce adjacent untracked segments
                if let Some((prev_off, prev_len)) = out.last_mut() {
                    if prev_off.saturating_add(*prev_len) == cursor {
                        *prev_len = prev_len.saturating_add(seg_end - cursor);
                        cursor = seg_end;
                        continue;
                    }
                }
                out.push((cursor, seg_end - cursor));
            }
            cursor = seg_end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_s3fifo_ghost_promotion_and_serialization_zero_disk() {
        let tracker = AccessTracker::new(5000);
        // First access -> Small (freq=1)
        tracker.record_fetch_range("Assets\\Hero.pak", 0, 1024 * 1024, 128 * 1024 * 1024);
        {
            let snap = tracker.snapshot();
            let e = snap.get("assets\\hero.pak").unwrap();
            assert_eq!(e.tier, QueueTier::Small);
            assert!(e.regions.contains_key(&0));
        }

        // Evict region 0 into Ghost, serialize in-memory, restore into a fresh tracker
        tracker.record_region_evicted("Assets\\Hero.pak", 0, true);
        let serialized = tracker.serialize_state();

        let restored = AccessTracker::new(5000);
        restored.deserialize_state(&serialized);
        // Re-access region 0 -> Ghost hit promotes straight to Main (freq=2)!
        restored.record_fetch_range("Assets\\Hero.pak", 0, 1024 * 1024, 128 * 1024 * 1024);
        assert_eq!(restored.ghost_hits.load(Ordering::Relaxed), 1);
        let snap2 = restored.snapshot();
        let e2 = snap2.get("assets\\hero.pak").unwrap();
        assert_eq!(e2.regions.get(&0).unwrap().tier, QueueTier::Main);
    }

    #[test]
    fn test_ghost_queue_bounded() {
        let tracker = AccessTracker::new(1000);
        for i in 0..(MAX_GHOST_ENTRIES + 500) {
            tracker.record_evicted(&format!("file_{}.dat", i), true);
        }
        let inner = tracker.inner.lock().unwrap();
        assert_eq!(inner.ghost_order.len(), MAX_GHOST_ENTRIES);
        assert_eq!(inner.ghost_set.len(), MAX_GHOST_ENTRIES);
    }

    #[test]
    fn test_idle_gap_prevents_slow_continuous_read_promotion() {
        let tracker = AccessTracker::new(80);
        let small_file_size = 40 * 1024 * 1024;
        let big_file_size = 128 * 1024 * 1024;

        // Simulate a slow continuous read lasting ~240ms (> 3x 80ms cooldown)
        // with callbacks every 30ms: neither whole-file nor 16 MiB region should promote.
        for i in 0..8u64 {
            tracker.record_fetch_range("slow_40m.bin", i * 64 * 1024, 64 * 1024, small_file_size);
            tracker.record_fetch_range(
                "slow_128m.pak",
                i * 64 * 1024,
                64 * 1024,
                big_file_size,
            );
            std::thread::sleep(Duration::from_millis(30));
        }

        {
            let snap = tracker.snapshot();
            let e_small = snap.get("slow_40m.bin").unwrap();
            assert_eq!(e_small.tier, QueueTier::Small);
            assert_eq!(e_small.freq, 1);

            let e_big = snap.get("slow_128m.pak").unwrap();
            let reg0 = e_big.regions.get(&0).unwrap();
            assert_eq!(reg0.tier, QueueTier::Small);
            assert_eq!(reg0.freq, 1);
        }

        // After a real idle gap (> 80ms), a subsequent callback MUST promote to Main.
        std::thread::sleep(Duration::from_millis(120));
        tracker.record_fetch_range("slow_40m.bin", 1024 * 1024, 64 * 1024, small_file_size);
        tracker.record_fetch_range("slow_128m.pak", 1024 * 1024, 64 * 1024, big_file_size);

        let snap2 = tracker.snapshot();
        let e_small2 = snap2.get("slow_40m.bin").unwrap();
        assert_eq!(e_small2.tier, QueueTier::Main);
        assert_eq!(e_small2.freq, 2);

        let e_big2 = snap2.get("slow_128m.pak").unwrap();
        let reg0_2 = e_big2.regions.get(&0).unwrap();
        assert_eq!(reg0_2.tier, QueueTier::Main);
        assert_eq!(reg0_2.freq, 2);
    }

    #[test]
    fn test_eviction_config_adversarial_watermarks_and_disk_guard_fail_safe() {
        // Inverted / out-of-range watermarks must never invert byte thresholds or panic
        let inverted = EvictionConfig {
            max_cache_bytes: 100 * 1024 * 1024,
            high_watermark_pct: 70,
            low_watermark_pct: 95,
            min_residency_secs: 0,
            emergency_watermark_pct: 50,
        };
        assert!(inverted.low_bytes() <= inverted.high_bytes());
        assert!(inverted.high_bytes() <= inverted.emergency_bytes());
        assert!(inverted.emergency_bytes() <= inverted.max_cache_bytes);

        // Extreme values (0 and u64::MAX / 255%) must not overflow or divide by zero
        let extreme = EvictionConfig {
            max_cache_bytes: u64::MAX,
            high_watermark_pct: 255,
            low_watermark_pct: 255,
            min_residency_secs: u64::MAX,
            emergency_watermark_pct: 255,
        };
        assert!(extreme.high_bytes() > 0);
        assert!(extreme.low_bytes() <= extreme.high_bytes());
        assert!(extreme.emergency_bytes() >= extreme.high_bytes());

        // Nonexistent path must fail-safe to false (never trigger false emergency eviction)
        assert!(!is_volume_critically_low(Path::new(
            r"Z:\__nonexistent_tidecache_volume_check__"
        )));
        // Real existing temp dir should return valid positive volume size
        let space = query_volume_space(&std::env::temp_dir());
        assert!(space.map(|(_, total)| total > 0).unwrap_or(false));

        // Large volume (>= 20 GiB): < 10 GiB or < 5% triggers emergency
        let vol_100g = 100 * 1024 * 1024 * 1024u64;
        assert!(is_space_critically_low(9 * 1024 * 1024 * 1024, vol_100g));
        assert!(!is_space_critically_low(11 * 1024 * 1024 * 1024, vol_100g));

        // Small dedicated partition / VHDX (< 20 GiB): < 5% triggers emergency
        let vol_64m = 64 * 1024 * 1024u64;
        assert!(is_space_critically_low(2 * 1024 * 1024, vol_64m));
        assert!(!is_space_critically_low(10 * 1024 * 1024, vol_64m));
        assert!(!is_space_critically_low(0, 0));
    }

    #[test]
    fn test_active_hit_promotes_small_to_main() {
        let tracker = AccessTracker::new(60_000);
        tracker.record_fetch_range("LoL\\Game.wad", 0, 4096, 128 * 1024 * 1024);
        {
            let snap = tracker.snapshot();
            let e = snap.get("lol\\game.wad").unwrap();
            assert_eq!(e.tier, QueueTier::Small);
            assert_eq!(e.freq, 1);
            assert_eq!(e.regions.get(&0).unwrap().tier, QueueTier::Small);
        }

        // Sharing violation during eviction proves the file/region is actively open
        tracker.record_active_hit("LoL\\Game.wad", Some(0));
        let snap2 = tracker.snapshot();
        let e2 = snap2.get("lol\\game.wad").unwrap();
        assert_eq!(e2.tier, QueueTier::Main);
        assert_eq!(e2.freq, 2);
        assert_eq!(e2.regions.get(&0).unwrap().tier, QueueTier::Main);
    }

    #[test]
    fn test_compute_untracked_orphan_ranges() {
        let mut tracked = HashSet::new();
        tracked.insert(1); // [16 MiB, 32 MiB) is hot & tracked
        // Allocated spans [0, 48 MiB) continuously + [64 MiB, 80 MiB)
        let allocated = vec![(0, 48 * 1024 * 1024), (64 * 1024 * 1024, 16 * 1024 * 1024)];
        let orphans = compute_untracked_orphan_ranges(&allocated, &tracked, REGION_SIZE);
        assert_eq!(
            orphans,
            vec![
                (0, 16 * 1024 * 1024),
                (32 * 1024 * 1024, 16 * 1024 * 1024),
                (64 * 1024 * 1024, 16 * 1024 * 1024),
            ]
        );
    }

    #[test]
    fn test_untracked_oldest_first_tie_breaking() {
        let now = Instant::now();
        let sys_now = std::time::SystemTime::now();
        let t_ancient = sys_now.checked_sub(Duration::from_secs(7 * 86_400)).unwrap();
        let t_recent = sys_now.checked_sub(Duration::from_secs(10)).unwrap();

        let make_cand = |rel: &str, bucket: u8, freq: u32, last_access: Instant| Candidate {
            path: PathBuf::from(rel),
            rel: rel.to_string(),
            offset: 0,
            length: -1,
            region_idx: None,
            priority_bucket: bucket,
            freq,
            last_access,
        };

        let mut cands = vec![
            make_cand("main_hot.pak", 2, 3, untracked_sort_last_access(now, Some(t_ancient))),
            make_cand("untracked_recent.bin", 1, 0, untracked_sort_last_access(now, Some(t_recent))),
            make_cand("tracked_scan.bin", 1, 1, untracked_sort_last_access(now, Some(t_ancient))),
            make_cand("untracked_missing_ts.bin", 1, 0, untracked_sort_last_access(now, None)),
            make_cand("untracked_ancient.bin", 1, 0, untracked_sort_last_access(now, Some(t_ancient))),
        ];
        sort_eviction_candidates(&mut cands);
        let order: Vec<&str> = cands.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(
            order,
            vec![
                "untracked_ancient.bin",
                "untracked_missing_ts.bin",
                "untracked_recent.bin",
                "tracked_scan.bin",
                "main_hot.pak",
            ]
        );
    }

    #[test]
    fn test_whole_only_forbids_partial_region_eviction() {
        // Normal 128 MiB file with tracked regions -> uses 16 MiB partial region eviction
        assert!(should_use_partial_region_eviction(
            128 * 1024 * 1024,
            true,
            false
        ));
        // WholeOnly 2.39 GiB file -> strictly forbidden from partial region eviction (whole-file only)
        assert!(!should_use_partial_region_eviction(
            2_390_000_000,
            true,
            true
        ));
        // Small file (< 64 MiB) -> whole-file only regardless
        assert!(!should_use_partial_region_eviction(
            32 * 1024 * 1024,
            true,
            false
        ));
    }
}
