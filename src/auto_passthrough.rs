use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const MAX_DIR_STATS: usize = 512;

/// Core asset file extensions that MUST NEVER be auto-promoted into a passthrough directory.
const CORE_ASSET_EXTS: &[&str] = &[
    ".exe", ".dll", ".pak", ".vpk", ".sav", ".save", ".ini", ".cfg",
];

#[derive(Debug, Default, Clone)]
struct DirWriteStats {
    orig_rel: String,
    writeback_bytes: u64,
    cfapi_read_hits: u64,
    has_core_asset: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutoPassthroughState {
    #[serde(default)]
    pub dirs: Vec<String>,
    #[serde(default)]
    pub excluded: Vec<String>,
}

struct AutoPassthroughInner {
    stats: HashMap<String, DirWriteStats>,
    /// Active auto-passthrough directories (persisted). Keyed by lowercase normalized relative path.
    active: HashMap<String, String>,
    /// User-revoked directories that must never be auto-promoted again. Lowercase normalized.
    excluded: HashSet<String>,
    /// Candidates that met the promotion threshold and are waiting for the next clean idle `Hot -> Cold`.
    pending_promote: HashMap<String, String>,
}

/// Phase 12B: Tracks pure-write heavy subdirectories (e.g. `Replays`, `CrashDumps`, `Patch`, `Temp`)
/// in memory with zero extra disk I/O, promotes them to NTFS passthrough junctions safely on idle
/// `Hot -> Cold`, and persists state/exclusions to `%LOCALAPPDATA%\TideCache\state\auto_passthrough.json`.
pub struct AutoPassthroughManager {
    state_file: Option<PathBuf>,
    threshold_bytes: AtomicU64,
    inner: Mutex<AutoPassthroughInner>,
}

pub fn default_auto_passthrough_state_file() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("state")
        .join("auto_passthrough.json")
}

/// Normalize a relative directory path to `\`-separated without leading/trailing separators.
pub fn clean_rel_dir(raw: &str) -> String {
    raw.trim()
        .replace('/', "\\")
        .trim_matches('\\')
        .to_string()
}

fn norm_rel_dir(raw: &str) -> String {
    clean_rel_dir(raw).to_ascii_lowercase()
}

/// Extract the immediate parent relative directory of a relative file path.
/// Returns `None` for root-level files (we never auto-passthrough the root directory).
pub fn parent_rel_dir(rel_file: &str) -> Option<String> {
    let cleaned = clean_rel_dir(rel_file);
    let (parent, _) = cleaned.rsplit_once('\\')?;
    let p = parent.trim_matches('\\');
    if p.is_empty() {
        None
    } else {
        Some(p.to_string())
    }
}

pub fn is_core_asset_path(rel_file: &str) -> bool {
    let lower = rel_file.trim().to_ascii_lowercase();
    CORE_ASSET_EXTS.iter().any(|ext| lower.ends_with(ext))
}

/// Shallow/recursive safety check on disk (bounded to 2048 entries) verifying a candidate directory
/// contains no core asset extensions before promoting it to passthrough.
pub fn dir_contains_core_assets(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > 2048 {
                // Be conservative if a huge unknown subtree is encountered
                return true;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_core_asset_path(&name) {
                    return true;
                }
            }
        }
    }
    false
}

impl AutoPassthroughManager {
    pub fn new(threshold_mb: u64, state_file: Option<PathBuf>) -> Self {
        let mut inner = AutoPassthroughInner {
            stats: HashMap::new(),
            active: HashMap::new(),
            excluded: HashSet::new(),
            pending_promote: HashMap::new(),
        };
        if let Some(ref p) = state_file {
            if let Ok(raw) = fs::read_to_string(p) {
                if let Ok(st) = serde_json::from_str::<AutoPassthroughState>(&raw) {
                    for ex in st.excluded {
                        let k = norm_rel_dir(&ex);
                        if !k.is_empty() {
                            inner.excluded.insert(k);
                        }
                    }
                    for d in st.dirs {
                        let clean = clean_rel_dir(&d);
                        let k = clean.to_ascii_lowercase();
                        if !k.is_empty() && !inner.excluded.contains(&k) {
                            inner.active.insert(k, clean);
                        }
                    }
                }
            }
        }
        Self {
            state_file,
            threshold_bytes: AtomicU64::new(threshold_mb.saturating_mul(1024 * 1024)),
            inner: Mutex::new(inner),
        }
    }

    pub fn set_threshold_mb(&self, threshold_mb: u64) {
        self.threshold_bytes
            .store(threshold_mb.saturating_mul(1024 * 1024), Ordering::Release);
    }

    pub fn threshold_bytes(&self) -> u64 {
        self.threshold_bytes.load(Ordering::Acquire)
    }

    /// Return sorted list of active auto-passthrough relative directories.
    pub fn active_dirs(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirs: Vec<String> = g.active.values().cloned().collect();
        dirs.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        dirs
    }

    /// Return sorted list of directories queued for promotion on the next clean `Hot -> Cold`.
    pub fn pending_dirs(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirs: Vec<String> = g.pending_promote.values().cloned().collect();
        dirs.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        dirs
    }

    pub fn is_excluded(&self, rel_dir: &str) -> bool {
        let k = norm_rel_dir(rel_dir);
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.excluded.contains(&k)
    }

    /// Record a completed writeback of `bytes` for `rel_file`.
    /// Promotes the file's parent directory into `pending_promote` if it reaches the threshold
    /// with 0 CFAPI read hits and no core assets.
    pub fn record_writeback(&self, rel_file: &str, bytes: u64) {
        let Some(parent) = parent_rel_dir(rel_file) else {
            return;
        };
        let key = parent.to_ascii_lowercase();
        let is_core = is_core_asset_path(rel_file);
        let threshold = self.threshold_bytes();

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.excluded.contains(&key) || g.active.contains_key(&key) {
            return;
        }
        // If an ancestor is already active or pending, skip child tracking.
        let covered_by_ancestor = g.active.keys().chain(g.pending_promote.keys()).any(|anc| {
            key.starts_with(anc.as_str()) && key.as_bytes().get(anc.len()) == Some(&b'\\')
        });
        if covered_by_ancestor {
            return;
        }

        if !g.stats.contains_key(&key) && g.stats.len() >= MAX_DIR_STATS {
            // Evict the lowest-writeback entry that is not pending promotion
            if let Some(victim) = g
                .stats
                .iter()
                .filter(|(k, _)| !g.pending_promote.contains_key(*k))
                .min_by_key(|(_, v)| v.writeback_bytes)
                .map(|(k, _)| k.clone())
            {
                g.stats.remove(&victim);
            } else {
                return;
            }
        }

        let entry = g.stats.entry(key.clone()).or_insert_with(|| DirWriteStats {
            orig_rel: parent.clone(),
            writeback_bytes: 0,
            cfapi_read_hits: 0,
            has_core_asset: false,
        });
        entry.orig_rel = parent.clone();
        entry.writeback_bytes = entry.writeback_bytes.saturating_add(bytes);
        if is_core {
            entry.has_core_asset = true;
            g.pending_promote.remove(&key);
            // Also taint any tracked ancestor if a core asset was written inside a descendant.
            let mut cur = key.as_str();
            while let Some((anc, _)) = cur.rsplit_once('\\') {
                if let Some(anc_st) = g.stats.get_mut(anc) {
                    anc_st.has_core_asset = true;
                }
                g.pending_promote.remove(anc);
                cur = anc;
            }
            return;
        }

        if threshold > 0 {
            let eligible = g
                .stats
                .get(&key)
                .map(|st| {
                    st.writeback_bytes >= threshold
                        && st.cfapi_read_hits == 0
                        && !st.has_core_asset
                })
                .unwrap_or(false);
            if eligible && !g.pending_promote.contains_key(&key) {
                g.pending_promote.insert(key, parent.clone());
                crate::tc_info!(
                    "ENTRY",
                    "auto-passthrough candidate queued (pure write >= {} MiB): {}",
                    threshold / (1024 * 1024),
                    parent
                );
            }
        }
    }

    /// Record a CFAPI hydration read hit for `rel_file`.
    /// Marks its parent directory and all ancestor directories as read-active so they are never
    /// mistakenly auto-promoted to passthrough.
    pub fn record_cfapi_read(&self, rel_file: &str) {
        let Some(parent) = parent_rel_dir(rel_file) else {
            return;
        };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut cur_orig = parent.as_str();
        loop {
            let key = cur_orig.to_ascii_lowercase();
            g.pending_promote.remove(&key);
            if let Some(st) = g.stats.get_mut(&key) {
                st.cfapi_read_hits = st.cfapi_read_hits.saturating_add(1);
            } else if g.stats.len() < MAX_DIR_STATS {
                g.stats.insert(
                    key,
                    DirWriteStats {
                        orig_rel: cur_orig.to_string(),
                        writeback_bytes: 0,
                        cfapi_read_hits: 1,
                        has_core_asset: false,
                    },
                );
            }
            match cur_orig.rsplit_once('\\') {
                Some((anc, _)) if !anc.is_empty() => cur_orig = anc,
                _ => break,
            }
        }
    }

    /// Drain eligible pending candidates, re-verifying against `cold_store` and `sync_root`
    /// that none contain core assets. Caller should create junctions and call `mark_promoted`
    /// for each directory that succeeded.
    pub fn take_eligible_pending(&self, cold_store: &Path, sync_root: &Path) -> Vec<String> {
        if self.threshold_bytes() == 0 {
            return Vec::new();
        }
        let candidates: Vec<(String, String)> = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.pending_promote
                .iter()
                .filter(|(k, _)| !g.excluded.contains(*k) && !g.active.contains_key(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut eligible = Vec::new();
        let mut tainted = Vec::new();
        for (k, rel) in candidates {
            if dir_contains_core_assets(&cold_store.join(&rel))
                || dir_contains_core_assets(&sync_root.join(&rel))
            {
                tainted.push(k);
            } else {
                eligible.push(rel);
            }
        }
        if !tainted.is_empty() {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for k in tainted {
                g.pending_promote.remove(&k);
                if let Some(st) = g.stats.get_mut(&k) {
                    st.has_core_asset = true;
                }
            }
        }
        eligible
    }

    /// Mark a candidate as actively promoted (after junction creation succeeded) and persist.
    pub fn mark_promoted(&self, rel_dir: &str) {
        let clean = clean_rel_dir(rel_dir);
        let key = clean.to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        let snapshot = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.pending_promote.remove(&key);
            if g.excluded.contains(&key) {
                return;
            }
            g.active.insert(key, clean);
            Self::build_state_locked(&g)
        };
        self.persist_state(&snapshot);
    }

    /// User-initiated one-click revoke: removes `rel_dir` from active & pending lists,
    /// adds it to `excluded` so it is never auto-added again, and persists to disk.
    /// Returns `true` if the directory was previously active or pending.
    pub fn remove_and_exclude(&self, rel_dir: &str) -> bool {
        let clean = clean_rel_dir(rel_dir);
        let key = clean.to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        let (was_present, snapshot) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let removed_active = g.active.remove(&key).is_some();
            let removed_pending = g.pending_promote.remove(&key).is_some();
            let newly_excluded = g.excluded.insert(key);
            let snap = Self::build_state_locked(&g);
            (removed_active || removed_pending || newly_excluded, snap)
        };
        self.persist_state(&snapshot);
        was_present
    }

    fn build_state_locked(g: &AutoPassthroughInner) -> AutoPassthroughState {
        let mut dirs: Vec<String> = g.active.values().cloned().collect();
        dirs.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        let mut excluded: Vec<String> = g.excluded.iter().cloned().collect();
        excluded.sort();
        AutoPassthroughState { dirs, excluded }
    }

    fn persist_state(&self, state: &AutoPassthroughState) {
        let Some(ref path) = self.state_file else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(state) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_ok() {
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::write(path, &json);
                let _ = fs::remove_file(&tmp);
            }
        } else {
            let _ = fs::write(path, &json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_passthrough_threshold_read_hits_and_core_asset_filter() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_auto_pt_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold = base.join("cold");
        let sync = base.join("sync");
        fs::create_dir_all(cold.join("Replays")).unwrap();
        fs::create_dir_all(cold.join("GameAssets")).unwrap();
        fs::create_dir_all(cold.join("Binaries")).unwrap();
        fs::create_dir_all(&sync).unwrap();

        let state_file = base.join("auto_passthrough.json");
        let mgr = AutoPassthroughManager::new(256, Some(state_file.clone()));

        // 1. Root-level file must NEVER be promoted
        mgr.record_writeback("root_dump.bin", 300 * 1024 * 1024);
        assert!(mgr.pending_dirs().is_empty());

        // 2. Directory with CFAPI read hit must NEVER be promoted even above 256 MiB
        mgr.record_cfapi_read(r"GameAssets\Sub\tex.dds");
        mgr.record_writeback(r"GameAssets\temp_cache.bin", 300 * 1024 * 1024);
        assert!(
            !mgr.pending_dirs()
                .iter()
                .any(|d| d.eq_ignore_ascii_case("GameAssets")),
            "ancestor of read-hit file must never be promoted"
        );

        // 3. Directory containing core asset extension (.pak / .exe / .sav) must NEVER be promoted
        mgr.record_writeback(r"Binaries\game.exe", 1024);
        mgr.record_writeback(r"Binaries\huge_temp.dat", 300 * 1024 * 1024);
        assert!(
            !mgr.pending_dirs()
                .iter()
                .any(|d| d.eq_ignore_ascii_case("Binaries")),
            "dir with core asset extension must never be promoted"
        );

        // 4. Pure-write directory reaching >= 256 MiB with 0 read hits IS queued for promotion
        mgr.record_writeback(r"Replays\match1.rofl", 150 * 1024 * 1024);
        assert!(mgr.pending_dirs().is_empty(), "below 256 MiB must not trigger");
        mgr.record_writeback(r"Replays\match2.rofl", 120 * 1024 * 1024);
        assert_eq!(mgr.pending_dirs(), vec!["Replays".to_string()]);

        // 5. Eligible check passes on clean dir, mark_promoted persists to JSON
        let eligible = mgr.take_eligible_pending(&cold, &sync);
        assert_eq!(eligible, vec!["Replays".to_string()]);
        mgr.mark_promoted("Replays");
        assert_eq!(mgr.active_dirs(), vec!["Replays".to_string()]);
        assert!(mgr.pending_dirs().is_empty());

        // Reload from disk verifies persistence
        let mgr2 = AutoPassthroughManager::new(256, Some(state_file.clone()));
        assert_eq!(mgr2.active_dirs(), vec!["Replays".to_string()]);

        // 6. Revoke & exclude prevents future re-promotion even after another 300 MiB write
        assert!(mgr2.remove_and_exclude("Replays"));
        assert!(mgr2.active_dirs().is_empty());
        assert!(mgr2.is_excluded("Replays"));
        mgr2.record_writeback(r"Replays\match3.rofl", 300 * 1024 * 1024);
        assert!(
            mgr2.pending_dirs().is_empty(),
            "excluded dir must never be re-promoted"
        );

        // Reload confirms exclusion persisted
        let mgr3 = AutoPassthroughManager::new(256, Some(state_file));
        assert!(mgr3.active_dirs().is_empty());
        assert!(mgr3.is_excluded("Replays"));

        let _ = fs::remove_dir_all(&base);
    }
}
