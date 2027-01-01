use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::entry::normalize_win_path;
use crate::logging::unix_now_ms;

const STATE_VERSION: u32 = 1;
const RING_CAPACITY: usize = 512;
pub const DEFAULT_ATTRIBUTION_WINDOW_MS: u64 = 15_000;
const CLOCK_SKEW_TOLERANCE_MS: u64 = 2_000;
const PID4_MAX_LCA_ASCENT_DEPTH: usize = 2;

/// A learned `(game_root, ext)` rule promoted to dual-state `WholeOnly` hydration (0% or 100%).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WholeOnlyRule {
    pub game_root: String,
    pub ext: String,
    pub promoted_at: u64,
    pub reason: String,
}

/// A directory auto-demoted to Passthrough by the oversized-file safety valve (`> 20% max_cache`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoPassthroughEntry {
    pub dir: String,
    pub added_at: u64,
    pub reason: String,
    #[serde(default)]
    pub trigger_file: String,
    #[serde(default)]
    pub trigger_file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultHealingState {
    pub version: u32,
    #[serde(default)]
    pub whole_only_rules: Vec<WholeOnlyRule>,
    #[serde(default)]
    pub auto_passthrough_dirs: Vec<AutoPassthroughEntry>,
}

impl Default for FaultHealingState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            whole_only_rules: Vec::new(),
            auto_passthrough_dirs: Vec::new(),
        }
    }
}

/// A crash record parsed from Windows `Application` Event Log (`Event ID 1000 / 1001`) or injected in tests.
#[derive(Debug, Clone)]
pub struct CrashEvent {
    pub event_id: u32,
    pub timestamp_ms: u64,
    pub pid: u32,
    pub faulting_app_path: String,
    pub exception_code: Option<String>,
}

/// Outcome of attributing a crash event against the recent `PARTIAL` fetch ring buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributionDecision {
    PromoteWholeOnly {
        rule: WholeOnlyRule,
        recent_touched_files: Vec<String>,
        newly_added: bool,
    },
    AutoPassthrough {
        entry: AutoPassthroughEntry,
        newly_added: bool,
    },
}

#[derive(Debug, Clone)]
struct PartialFetchRecord {
    timestamp_ms: u64,
    pid: u32,
    rel_path_orig: String,
    rel_path_norm: String,
    ext: String,
    file_size: u64,
}

pub fn default_fault_healing_state_file(sync_root: &Path) -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("state");
    let guid = crate::ipc::guid_short_for_sync_root(sync_root);
    base.join(format!("fault_healing_{}.json", guid))
}

/// Normalize a relative path to lowercase, `\`-separated, with no leading/trailing `\`.
pub fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('/', "\\")
        .trim_matches('\\')
        .to_lowercase()
}

/// Extract normalized lowercase final extension with leading `.` (e.g. `Map11.wad.client` -> `.client`,
/// `pakchunk0.pak` -> `.pak`, `README` -> `""`).
pub fn extract_normalized_ext(rel_path: &str) -> String {
    let norm = normalize_rel_path(rel_path);
    let file_name = norm.rsplit('\\').next().unwrap_or("");
    if file_name.is_empty() {
        return String::new();
    }
    match file_name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < file_name.len() => file_name[idx..].to_string(),
        _ => String::new(),
    }
}

/// Parent directory of a normalized relative file path (`a\b\c.bin` -> `a\b`; `c.bin` -> `""`).
fn parent_dir_of_norm(norm_path: &str) -> String {
    match norm_path.rsplit_once('\\') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn dir_depth(norm_dir: &str) -> usize {
    if norm_dir.is_empty() {
        0
    } else {
        norm_dir.split('\\').filter(|s| !s.is_empty()).count()
    }
}

/// Longest common directory prefix (LCA) of two normalized relative directory paths.
pub fn lca_dir(a: &str, b: &str) -> String {
    if a.is_empty() || b.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    for (pa, pb) in a.split('\\').zip(b.split('\\')) {
        if !pa.is_empty() && pa == pb {
            parts.push(pa);
        } else {
            break;
        }
    }
    parts.join("\\")
}

/// Longest common directory prefix across a non-empty slice of normalized directory paths.
fn lca_dir_many(dirs: &[String]) -> String {
    let Some(first) = dirs.first() else {
        return String::new();
    };
    let mut acc = first.clone();
    for d in &dirs[1..] {
        acc = lca_dir(&acc, d);
        if acc.is_empty() {
            break;
        }
    }
    acc
}

/// Strip any configured managed root prefix (`entry_path`, `sync_root`, `cold_store`) from a
/// full Windows executable path, returning a normalized lowercase relative path if inside.
fn strip_managed_root(full_path: &str, managed_roots_norm: &[String]) -> Option<String> {
    if full_path.trim().is_empty() {
        return None;
    }
    let norm_full = normalize_win_path(Path::new(full_path.trim()));
    for root in managed_roots_norm {
        if root.is_empty() {
            continue;
        }
        if let Some(rest) = norm_full.strip_prefix(root.as_str()) {
            if let Some(stripped) = rest.strip_prefix('\\') {
                let rel = stripped.trim_matches('\\');
                if !rel.is_empty() {
                    return Some(rel.to_string());
                }
            }
        }
    }
    None
}

/// Check whether `norm_rel_file` resides inside `norm_game_root` on a strict path-separator boundary.
fn is_file_under_game_root(norm_rel_file: &str, norm_game_root: &str) -> bool {
    if norm_game_root.is_empty() {
        return false;
    }
    norm_rel_file
        .strip_prefix(norm_game_root)
        .map(|rest| rest.starts_with('\\'))
        .unwrap_or(false)
}

/// Central Fault-Driven Auto-Escalation engine ("Fail-Once, Never-Twice"):
/// - Hot-path zero-syscall ring buffer for recent `PARTIAL` hydrations
/// - Crash attribution (`PID` exact match + LCA + empty-prefix guardrail + `PID 4` fallback)
/// - Persistent `(game_root, ext)` `WholeOnly` rule set & oversized-file `AutoPassthrough` state
pub struct FaultHealingEngine {
    state_file: Option<PathBuf>,
    managed_roots_norm: Vec<String>,
    max_cache_bytes: u64,
    attribution_window_ms: u64,
    ring: Mutex<VecDeque<PartialFetchRecord>>,
    state: RwLock<FaultHealingState>,
    has_rules: AtomicBool,
}

impl FaultHealingEngine {
    pub fn new(
        state_file: Option<PathBuf>,
        managed_roots: Vec<PathBuf>,
        max_cache_bytes: u64,
    ) -> Arc<Self> {
        let managed_roots_norm: Vec<String> = managed_roots
            .iter()
            .map(|p| normalize_win_path(p))
            .filter(|s| !s.is_empty())
            .collect();

        let loaded_state = state_file
            .as_deref()
            .and_then(Self::load_state_file)
            .unwrap_or_default();
        let has_rules = !loaded_state.whole_only_rules.is_empty();

        if has_rules || !loaded_state.auto_passthrough_dirs.is_empty() {
            crate::tc_info!(
                "HEAL",
                "restored fault-healing state: whole_only_rules={} auto_passthrough_dirs={}",
                loaded_state.whole_only_rules.len(),
                loaded_state.auto_passthrough_dirs.len()
            );
        }

        Arc::new(Self {
            state_file,
            managed_roots_norm,
            max_cache_bytes,
            attribution_window_ms: DEFAULT_ATTRIBUTION_WINDOW_MS,
            ring: Mutex::new(VecDeque::with_capacity(RING_CAPACITY)),
            state: RwLock::new(loaded_state),
            has_rules: AtomicBool::new(has_rules),
        })
    }

    fn load_state_file(path: &Path) -> Option<FaultHealingState> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                crate::tc_warn!(
                    "HEAL",
                    "failed to read fault-healing state {} (degrading to empty): {}",
                    path.display(),
                    e
                );
                return None;
            }
        };
        match serde_json::from_str::<FaultHealingState>(&raw) {
            Ok(mut st) if st.version == STATE_VERSION => {
                // Normalize loaded rules defensively
                for r in &mut st.whole_only_rules {
                    r.game_root = normalize_rel_path(&r.game_root);
                    r.ext = r.ext.trim().to_lowercase();
                }
                st.whole_only_rules.retain(|r| !r.game_root.is_empty());
                for d in &mut st.auto_passthrough_dirs {
                    d.dir = normalize_rel_path(&d.dir);
                }
                st.auto_passthrough_dirs.retain(|d| !d.dir.is_empty());
                Some(st)
            }
            Ok(other) => {
                crate::tc_warn!(
                    "HEAL",
                    "unsupported fault-healing state version {} in {} (degrading to empty)",
                    other.version,
                    path.display()
                );
                None
            }
            Err(e) => {
                crate::tc_warn!(
                    "HEAL",
                    "corrupted fault-healing state {} (degrading to empty): {}",
                    path.display(),
                    e
                );
                None
            }
        }
    }

    fn save_state_atomic(&self, st: &FaultHealingState) -> Result<()> {
        let Some(ref path) = self.state_file else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create fault-healing state dir {}", parent.display())
            })?;
        }
        let body = serde_json::to_string_pretty(st)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, body)
            .with_context(|| format!("failed to write temp fault-healing state {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| {
            format!(
                "failed to atomically replace fault-healing state {}",
                path.display()
            )
        })?;
        Ok(())
    }

    #[inline]
    pub fn has_rules(&self) -> bool {
        self.has_rules.load(Ordering::Acquire)
    }

    /// Hot-path check: returns `true` if `rel_path` matches any persisted `WholeOnly` rule.
    /// Zero lock contention when no rules exist.
    #[inline]
    pub fn is_whole_only(&self, rel_path: &str) -> bool {
        if !self.has_rules.load(Ordering::Acquire) {
            return false;
        }
        let norm = normalize_rel_path(rel_path);
        let ext = extract_normalized_ext(&norm);
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .whole_only_rules
            .iter()
            .any(|r| r.ext == ext && is_file_under_game_root(&norm, &r.game_root))
    }

    /// Record a `PARTIAL` hydration event in the hot-path ring buffer.
    pub fn record_partial_fetch(&self, pid: u32, rel_path: &str, file_size: u64) {
        self.record_partial_fetch_at(unix_now_ms(), pid, rel_path, file_size);
    }

    /// Deterministic variant for unit tests with explicit `timestamp_ms`.
    pub fn record_partial_fetch_at(
        &self,
        timestamp_ms: u64,
        pid: u32,
        rel_path: &str,
        file_size: u64,
    ) {
        if file_size == 0 || rel_path.is_empty() {
            return;
        }
        let rel_path_norm = normalize_rel_path(rel_path);
        if rel_path_norm.is_empty() {
            return;
        }
        let ext = extract_normalized_ext(&rel_path_norm);
        let rec = PartialFetchRecord {
            timestamp_ms,
            pid,
            rel_path_orig: rel_path.replace('/', "\\"),
            rel_path_norm,
            ext,
            file_size,
        };
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        if ring.len() >= RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(rec);
    }

    pub fn rules_snapshot(&self) -> Vec<WholeOnlyRule> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .whole_only_rules
            .clone()
    }

    pub fn auto_passthrough_snapshot(&self) -> Vec<AutoPassthroughEntry> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_passthrough_dirs
            .clone()
    }

    pub fn remove_rule(&self, game_root: &str, ext: &str) -> bool {
        let norm_root = normalize_rel_path(game_root);
        let norm_ext = ext.trim().to_lowercase();
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let before = st.whole_only_rules.len();
        st.whole_only_rules
            .retain(|r| !(r.game_root == norm_root && r.ext == norm_ext));
        let removed = st.whole_only_rules.len() != before;
        if removed {
            self.has_rules
                .store(!st.whole_only_rules.is_empty(), Ordering::Release);
            if let Err(e) = self.save_state_atomic(&st) {
                crate::tc_warn!("HEAL", "failed to persist rule removal: {:#}", e);
            }
        }
        removed
    }

    pub fn clear_rules(&self) -> usize {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let count = st.whole_only_rules.len();
        if count > 0 {
            st.whole_only_rules.clear();
            self.has_rules.store(false, Ordering::Release);
            if let Err(e) = self.save_state_atomic(&st) {
                crate::tc_warn!("HEAL", "failed to persist clear_rules: {:#}", e);
            }
        }
        count
    }

    pub fn remove_auto_passthrough(&self, dir: &str) -> bool {
        let norm_dir = normalize_rel_path(dir);
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let before = st.auto_passthrough_dirs.len();
        st.auto_passthrough_dirs.retain(|e| e.dir != norm_dir);
        let removed = st.auto_passthrough_dirs.len() != before;
        if removed {
            if let Err(e) = self.save_state_atomic(&st) {
                crate::tc_warn!("HEAL", "failed to persist auto-passthrough removal: {:#}", e);
            }
        }
        removed
    }

    /// Attribute a crash event against the recent `PARTIAL` fetch ring buffer and persist
    /// the resulting `WholeOnly` rule or oversized-file `AutoPassthrough` decision.
    pub fn handle_crash_event(&self, event: CrashEvent) -> Option<AttributionDecision> {
        let exe_rel = strip_managed_root(&event.faulting_app_path, &self.managed_roots_norm);
        let exe_dir = exe_rel.as_deref().map(parent_dir_of_norm);

        let window_records: Vec<PartialFetchRecord> = {
            let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.iter()
                .filter(|r| {
                    let delta = event.timestamp_ms.saturating_sub(r.timestamp_ms);
                    let ahead = r.timestamp_ms.saturating_sub(event.timestamp_ms);
                    delta <= self.attribution_window_ms && ahead <= CLOCK_SKEW_TOLERANCE_MS
                })
                .cloned()
                .collect()
        };

        if window_records.is_empty() {
            return None;
        }

        // 1. Primary path: exact PID match
        let pid_matches: Vec<&PartialFetchRecord> = if event.pid != 0 {
            window_records
                .iter()
                .filter(|r| r.pid == event.pid)
                .collect()
        } else {
            Vec::new()
        };

        let (game_root, target_ext, matched_recs): (String, String, Vec<&PartialFetchRecord>) =
            if !pid_matches.is_empty() {
                // Anchor on the most recent matched record's extension
                let anchor = pid_matches.last().unwrap();
                let ext = anchor.ext.clone();
                let same_ext: Vec<&PartialFetchRecord> =
                    pid_matches.iter().copied().filter(|r| r.ext == ext).collect();
                let file_dirs: Vec<String> = same_ext
                    .iter()
                    .map(|r| parent_dir_of_norm(&r.rel_path_norm))
                    .collect();
                let files_lca = lca_dir_many(&file_dirs);

                let root = if let Some(ref ed) = exe_dir {
                    let mut all_dirs = Vec::with_capacity(file_dirs.len() + 1);
                    all_dirs.push(ed.clone());
                    all_dirs.extend(file_dirs.iter().cloned());
                    let combined_lca = lca_dir_many(&all_dirs);
                    if !combined_lca.is_empty() {
                        combined_lca
                    } else {
                        // Empty-prefix guardrail: never promote the managed root itself
                        files_lca
                    }
                } else {
                    // Out-of-root exe: use common parent directory of matched same-ext files
                    files_lca
                };

                if root.is_empty() {
                    return None;
                }
                (root, ext, same_ext)
            } else if let Some(ref ed) = exe_dir {
                // 2. Secondary fallback: PID 4 / empty ProcessInfo (Cache Manager read-ahead)
                if ed.is_empty() {
                    return None;
                }
                let exe_depth = dir_depth(ed);
                let mut best: Option<(usize, u64, String, String)> = None;
                let mut candidates: Vec<(&PartialFetchRecord, String)> = Vec::new();
                for r in window_records.iter().filter(|r| r.pid == 0 || r.pid == 4) {
                    let fdir = parent_dir_of_norm(&r.rel_path_norm);
                    let common = lca_dir(ed, &fdir);
                    if common.is_empty() {
                        continue;
                    }
                    let common_depth = dir_depth(&common);
                    let ascent = exe_depth.saturating_sub(common_depth);
                    if ascent > PID4_MAX_LCA_ASCENT_DEPTH {
                        continue;
                    }
                    candidates.push((r, common.clone()));
                    let replace = match &best {
                        None => true,
                        Some((best_depth, best_ts, _, _)) => {
                            common_depth > *best_depth
                                || (common_depth == *best_depth && r.timestamp_ms >= *best_ts)
                        }
                    };
                    if replace {
                        best = Some((common_depth, r.timestamp_ms, common, r.ext.clone()));
                    }
                }
                let (_, _, root, ext) = best?;
                let same_ext: Vec<&PartialFetchRecord> = candidates
                    .into_iter()
                    .filter(|(r, _)| r.ext == ext && is_file_under_game_root(&r.rel_path_norm, &root))
                    .map(|(r, _)| r)
                    .collect();
                if same_ext.is_empty() {
                    return None;
                }
                (root, ext, same_ext)
            } else {
                return None;
            };

        let reason = match event.exception_code.as_deref().filter(|s| !s.is_empty()) {
            Some(code) => format!("event_{}_{}", event.event_id, code.to_lowercase()),
            None => format!("event_{}", event.event_id),
        };
        let now_secs = event.timestamp_ms / 1000;

        // Safety valve: oversized file (> max_cache_bytes * 20%) -> reversible AutoPassthrough
        if self.max_cache_bytes > 0 {
            let threshold = self.max_cache_bytes / 5;
            if let Some(largest) = matched_recs.iter().max_by_key(|r| r.file_size) {
                if largest.file_size > threshold {
                    let entry = AutoPassthroughEntry {
                        dir: game_root.clone(),
                        added_at: now_secs,
                        reason,
                        trigger_file: largest.rel_path_orig.clone(),
                        trigger_file_size: largest.file_size,
                    };
                    let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
                    let exists = st
                        .auto_passthrough_dirs
                        .iter()
                        .any(|d| d.dir == entry.dir);
                    if !exists {
                        st.auto_passthrough_dirs.push(entry.clone());
                        if let Err(e) = self.save_state_atomic(&st) {
                            crate::tc_warn!(
                                "HEAL",
                                "failed to persist auto-passthrough {}: {:#}",
                                entry.dir,
                                e
                            );
                        }
                    }
                    return Some(AttributionDecision::AutoPassthrough {
                        entry,
                        newly_added: !exists,
                    });
                }
            }
        }

        // Collect unique recent touched files in this game_root + ext for immediate background completion
        let mut recent_touched_files: Vec<String> = Vec::new();
        for r in &matched_recs {
            if !recent_touched_files
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&r.rel_path_orig))
            {
                recent_touched_files.push(r.rel_path_orig.clone());
            }
        }

        let rule = WholeOnlyRule {
            game_root,
            ext: target_ext,
            promoted_at: now_secs,
            reason,
        };

        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let exists = st
            .whole_only_rules
            .iter()
            .any(|r| r.game_root == rule.game_root && r.ext == rule.ext);
        if !exists {
            st.whole_only_rules.push(rule.clone());
            self.has_rules.store(true, Ordering::Release);
            if let Err(e) = self.save_state_atomic(&st) {
                crate::tc_warn!(
                    "HEAL",
                    "failed to persist WholeOnly rule ({}, {}): {:#}",
                    rule.game_root,
                    rule.ext,
                    e
                );
            }
        }

        Some(AttributionDecision::PromoteWholeOnly {
            rule,
            recent_touched_files,
            newly_added: !exists,
        })
    }
}

// ============================================================================
// Read-Only Windows Application Event Log Monitor (Event ID 1000 / 1001)
// ============================================================================

/// Parse an RFC3339-like Windows Event Log `SystemTime` (e.g. `2026-12-31T23:52:15.1234567Z`)
/// into Unix epoch milliseconds.
pub fn parse_event_system_time_ms(ts: &str) -> Option<u64> {
    // Format: YYYY-MM-DDTHH:MM:SS(.frac)?Z
    let s = ts.trim().trim_end_matches('Z');
    let (date_part, time_part) = s.split_once('T')?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: i64 = d_it.next()?.parse().ok()?;
    let day: i64 = d_it.next()?.parse().ok()?;
    let (hms, frac) = match time_part.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time_part, ""),
    };
    let mut t_it = hms.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let sec: i64 = t_it.next()?.parse().ok()?;
    let ms: u64 = if frac.is_empty() {
        0
    } else {
        let mut padded = frac.chars().take(3).collect::<String>();
        while padded.len() < 3 {
            padded.push('0');
        }
        padded.parse().unwrap_or(0)
    };
    // Civil date to days since 1970-01-01 (Howard Hinnant algorithm)
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    if days < 0 {
        return None;
    }
    let secs = (days as u64) * 86_400 + (hour as u64) * 3600 + (min as u64) * 60 + (sec as u64);
    Some(secs * 1000 + ms)
}

fn xml_attr_value<'a>(xml: &'a str, tag_prefix: &str, attr_name: &str) -> Option<&'a str> {
    let start = xml.find(tag_prefix)?;
    let rest = &xml[start..];
    let tag_end = rest.find('>')?;
    let tag = &rest[..tag_end];
    let pat_sq = format!("{}='", attr_name);
    if let Some(i) = tag.find(&pat_sq) {
        let v = &tag[i + pat_sq.len()..];
        let end = v.find('\'')?;
        return Some(&v[..end]);
    }
    let pat_dq = format!("{}=\"", attr_name);
    if let Some(i) = tag.find(&pat_dq) {
        let v = &tag[i + pat_dq.len()..];
        let end = v.find('"')?;
        return Some(&v[..end]);
    }
    None
}

fn xml_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{}", tag);
    let start = xml.find(&open)?;
    let after_open = &xml[start + open.len()..];
    let gt = after_open.find('>')?;
    let content = &after_open[gt + 1..];
    let close = format!("</{}>", tag);
    let end = content.find(&close)?;
    Some(content[..end].trim())
}

fn xml_data_elements(xml: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    let mut cursor = xml;
    while let Some(pos) = cursor.find("<Data") {
        let rest = &cursor[pos + 5..];
        let Some(gt) = rest.find('>') else { break };
        let attrs = &rest[..gt];
        let name = if let Some(i) = attrs.find("Name='") {
            let v = &attrs[i + 6..];
            v.find('\'').map(|e| v[..e].to_string())
        } else if let Some(i) = attrs.find("Name=\"") {
            let v = &attrs[i + 6..];
            v.find('"').map(|e| v[..e].to_string())
        } else {
            None
        };
        if attrs.ends_with('/') {
            out.push((name, String::new()));
            cursor = &rest[gt + 1..];
            continue;
        }
        let body_start = &rest[gt + 1..];
        let Some(close) = body_start.find("</Data>") else {
            break;
        };
        let val = body_start[..close]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'");
        out.push((name, val));
        cursor = &body_start[close + 7..];
    }
    out
}

fn parse_pid_str(raw: &str) -> u32 {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        s.parse::<u32>()
            .or_else(|_| u32::from_str_radix(s, 16))
            .unwrap_or(0)
    }
}

/// Parse a Windows `Application` Event Log XML record (`Event ID 1000` or `1001`) into
/// `(record_id, Option<CrashEvent>)`.
pub fn parse_application_event_xml(xml: &str) -> (u64, Option<CrashEvent>) {
    let record_id = xml_tag_text(xml, "EventRecordID")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let event_id = xml_tag_text(xml, "EventID")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if event_id != 1000 && event_id != 1001 {
        return (record_id, None);
    }
    let timestamp_ms = xml_attr_value(xml, "<TimeCreated", "SystemTime")
        .and_then(parse_event_system_time_ms)
        .unwrap_or_else(unix_now_ms);
    let data = xml_data_elements(xml);

    if event_id == 1000 {
        let find_named = |n: &str| {
            data.iter()
                .find(|(k, _)| k.as_deref().map(|x| x.eq_ignore_ascii_case(n)).unwrap_or(false))
                .map(|(_, v)| v.clone())
        };
        let app_path = find_named("AppPath")
            .or_else(|| data.get(10).map(|(_, v)| v.clone()))
            .or_else(|| find_named("AppName"))
            .or_else(|| data.first().map(|(_, v)| v.clone()))
            .unwrap_or_default();
        let pid_str = find_named("ProcessId")
            .or_else(|| data.get(8).map(|(_, v)| v.clone()))
            .unwrap_or_default();
        let exc_code = find_named("ExceptionCode")
            .or_else(|| data.get(6).map(|(_, v)| v.clone()))
            .filter(|s| !s.is_empty());
        let pid = parse_pid_str(&pid_str);
        if app_path.is_empty() && pid == 0 {
            return (record_id, None);
        }
        return (
            record_id,
            Some(CrashEvent {
                event_id: 1000,
                timestamp_ms,
                pid,
                faulting_app_path: app_path,
                exception_code: exc_code,
            }),
        );
    }

    // Event ID 1001 (Windows Error Reporting): only handle APPCRASH / BEX / BEX64
    let is_appcrash = data.iter().any(|(_, v)| {
        let u = v.trim().to_ascii_uppercase();
        u == "APPCRASH" || u == "BEX" || u == "BEX64"
    });
    if !is_appcrash {
        return (record_id, None);
    }
    let app_path = data
        .iter()
        .find(|(k, v)| {
            k.as_deref()
                .map(|x| x.eq_ignore_ascii_case("AppPath"))
                .unwrap_or(false)
                || (v.len() > 3 && v.as_bytes().get(1) == Some(&b':') && v.to_ascii_lowercase().ends_with(".exe"))
        })
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    if app_path.is_empty() {
        return (record_id, None);
    }
    let exc_code = data
        .iter()
        .find(|(_, v)| {
            let s = v.trim();
            (s.starts_with("c000") || s.starts_with("0xc000") || s.starts_with("C000"))
                && s.len() <= 10
        })
        .map(|(_, v)| v.trim().to_string());
    (
        record_id,
        Some(CrashEvent {
            event_id: 1001,
            timestamp_ms,
            pid: 0,
            faulting_app_path: app_path,
            exception_code: exc_code,
        }),
    )
}

/// Background read-only monitor of the Windows `Application` Event Log (`Event ID 1000 / 1001`).
/// Runs under standard non-admin user privileges with zero DLL injection or process hooks.
pub struct EventLogMonitor {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EventLogMonitor {
    pub fn start(on_crash: Arc<dyn Fn(CrashEvent) + Send + Sync>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("tidecache-evtmon".to_string())
            .spawn(move || {
                Self::poll_loop(stop_bg, on_crash);
            })
            .ok();
        Self { stop, handle }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    fn poll_loop(stop: Arc<AtomicBool>, on_crash: Arc<dyn Fn(CrashEvent) + Send + Sync>) {
        let mut last_record_id = Self::query_latest_record_id().unwrap_or(0);
        crate::tc_debug!(
            "HEAL",
            "Application event log monitor active (starting after EventRecordID={})",
            last_record_id
        );
        while !stop.load(Ordering::Relaxed) {
            for _ in 0..10 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match Self::query_new_crash_events(last_record_id) {
                Ok((max_id, events)) => {
                    if max_id > last_record_id {
                        last_record_id = max_id;
                    }
                    for ev in events {
                        on_crash(ev);
                    }
                }
                Err(e) => {
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Warn,
                        "HEAL",
                        "evtlog_poll_err",
                        "Application event log poll error: {:#}",
                        e
                    );
                }
            }
        }
    }

    fn query_latest_record_id() -> Result<u64> {
        use windows::core::PCWSTR;
        use windows::Win32::System::EventLog::{
            EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection,
            EVT_HANDLE,
        };
        let channel: Vec<u16> = "Application\0".encode_utf16().collect();
        let query: Vec<u16> = "*\0".encode_utf16().collect();
        unsafe {
            let h_query = EvtQuery(
                EVT_HANDLE::default(),
                PCWSTR(channel.as_ptr()),
                PCWSTR(query.as_ptr()),
                EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
            )
            .context("EvtQuery(latest) failed")?;
            let mut events = [0isize; 1];
            let mut returned: u32 = 0;
            let got = EvtNext(h_query, &mut events, 1000, 0, &mut returned).is_ok();
            let mut rec_id = 0u64;
            if got && returned == 1 && events[0] != 0 {
                let h_ev = EVT_HANDLE(events[0]);
                if let Ok(xml) = Self::render_event_xml(h_ev) {
                    rec_id = xml_tag_text(&xml, "EventRecordID")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                }
                let _ = EvtClose(h_ev);
            }
            let _ = EvtClose(h_query);
            Ok(rec_id)
        }
    }

    fn query_new_crash_events(after_record_id: u64) -> Result<(u64, Vec<CrashEvent>)> {
        use windows::core::PCWSTR;
        use windows::Win32::System::EventLog::{
            EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryForwardDirection,
            EVT_HANDLE,
        };
        let channel: Vec<u16> = "Application\0".encode_utf16().collect();
        let xpath = format!(
            "*[System[(EventID=1000 or EventID=1001) and EventRecordID > {}]]\0",
            after_record_id
        );
        let query: Vec<u16> = xpath.encode_utf16().collect();
        let mut max_id = after_record_id;
        let mut out = Vec::new();
        unsafe {
            let h_query = EvtQuery(
                EVT_HANDLE::default(),
                PCWSTR(channel.as_ptr()),
                PCWSTR(query.as_ptr()),
                EvtQueryChannelPath.0 | EvtQueryForwardDirection.0,
            )
            .context("EvtQuery(crash) failed")?;

            let mut batch = [0isize; 16];
            loop {
                let mut returned: u32 = 0;
                if EvtNext(h_query, &mut batch, 500, 0, &mut returned).is_err() || returned == 0 {
                    break;
                }
                for &raw_h in &batch[..returned as usize] {
                    if raw_h == 0 {
                        continue;
                    }
                    let h_ev = EVT_HANDLE(raw_h);
                    if let Ok(xml) = Self::render_event_xml(h_ev) {
                        let (rec_id, maybe_ev) = parse_application_event_xml(&xml);
                        if rec_id > max_id {
                            max_id = rec_id;
                        }
                        if let Some(ev) = maybe_ev {
                            out.push(ev);
                        }
                    }
                    let _ = EvtClose(h_ev);
                }
                if out.len() >= 64 {
                    break;
                }
            }
            let _ = EvtClose(h_query);
        }
        Ok((max_id, out))
    }

    unsafe fn render_event_xml(h_event: windows::Win32::System::EventLog::EVT_HANDLE) -> Result<String> {
        use windows::Win32::System::EventLog::{EvtRender, EvtRenderEventXml, EVT_HANDLE};
        let mut buf_used: u32 = 0;
        let mut prop_count: u32 = 0;
        let _ = EvtRender(
            EVT_HANDLE::default(),
            h_event,
            EvtRenderEventXml.0,
            0,
            None,
            &mut buf_used,
            &mut prop_count,
        );
        if buf_used == 0 || buf_used > 256 * 1024 {
            anyhow::bail!("unexpected EvtRender buffer size {}", buf_used);
        }
        let u16_len = (buf_used as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        EvtRender(
            EVT_HANDLE::default(),
            h_event,
            EvtRenderEventXml.0,
            (buf.len() * 2) as u32,
            Some(buf.as_mut_ptr() as *mut _),
            &mut buf_used,
            &mut prop_count,
        )
        .context("EvtRender(EventXml) failed")?;
        let actual_units = (buf_used as usize / 2).min(buf.len());
        let trimmed = match buf[..actual_units].iter().position(|&c| c == 0) {
            Some(z) => &buf[..z],
            None => &buf[..actual_units],
        };
        Ok(String::from_utf16_lossy(trimmed))
    }
}

impl Drop for EventLogMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_engine(max_cache_bytes: u64, state_file: Option<PathBuf>) -> Arc<FaultHealingEngine> {
        FaultHealingEngine::new(
            state_file,
            vec![
                PathBuf::from(r"D:\Games"),
                PathBuf::from(r"E:\TideCache\sync"),
                PathBuf::from(r"F:\GamesCold"),
            ],
            max_cache_bytes,
        )
    }

    #[test]
    fn test_lca_pid_attribution_lol_ue_unity_and_boundary_matching() {
        let eng = make_engine(50 * 1024 * 1024 * 1024, None);
        let t0 = 1_767_250_000_000u64;

        // LoL layout: exe under ...\Game\, data under ...\Game\DATA\FINAL\Champions\
        eng.record_partial_fetch_at(
            t0,
            4242,
            r"WeGameApps\rail_apps\英雄联盟(26)\Game\DATA\FINAL\Champions\Ahri.wad.client",
            64 * 1024 * 1024,
        );
        eng.record_partial_fetch_at(
            t0 + 500,
            4242,
            r"WeGameApps\rail_apps\英雄联盟(26)\Game\DATA\FINAL\Maps\Shipping\Map11.wad.client",
            2_390_000_000,
        );
        let dec = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 3_000,
                pid: 4242,
                faulting_app_path: r"D:\Games\WeGameApps\rail_apps\英雄联盟(26)\Game\League of Legends.exe".into(),
                exception_code: Some("0xc0000005".into()),
            })
            .expect("LoL crash must attribute");
        match dec {
            AttributionDecision::PromoteWholeOnly {
                rule,
                recent_touched_files,
                newly_added,
            } => {
                assert!(newly_added);
                assert_eq!(rule.game_root, r"wegameapps\rail_apps\英雄联盟(26)\game");
                assert_eq!(rule.ext, ".client");
                assert_eq!(rule.reason, "event_1000_0xc0000005");
                assert_eq!(recent_touched_files.len(), 2);
            }
            other => panic!("expected PromoteWholeOnly, got {:?}", other),
        }

        // Matches sibling WADs under game_root, rejects prefix-collision sibling dir & other exts
        assert!(eng.is_whole_only(r"WeGameApps\rail_apps\英雄联盟(26)\Game\DATA\FINAL\Lux.wad.client"));
        assert!(!eng.is_whole_only(r"WeGameApps\rail_apps\英雄联盟(26)\Game2\DATA\Lux.wad.client"));
        assert!(!eng.is_whole_only(r"WeGameApps\rail_apps\英雄联盟(26)\Game\Logs\r3dlog.txt"));

        // UE4/UE5 layout: <Game>\<Project>\Binaries\Win64\Game.exe vs <Game>\<Project>\Content\Paks\chunk0.pak
        eng.record_partial_fetch_at(
            t0 + 10_000,
            7777,
            r"MyUEGame\MyProject\Content\Paks\pakchunk0-WindowsNoEditor.pak",
            512 * 1024 * 1024,
        );
        let ue_dec = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 12_000,
                pid: 7777,
                faulting_app_path: r"D:\Games\MyUEGame\MyProject\Binaries\Win64\MyProject-Win64-Shipping.exe".into(),
                exception_code: Some("0xc0000005".into()),
            })
            .expect("UE crash must attribute");
        match ue_dec {
            AttributionDecision::PromoteWholeOnly { rule, .. } => {
                assert_eq!(rule.game_root, r"myuegame\myproject");
                assert_eq!(rule.ext, ".pak");
            }
            other => panic!("expected PromoteWholeOnly, got {:?}", other),
        }
    }

    #[test]
    fn test_window_expiry_and_empty_lca_guardrail_and_out_of_root_exe() {
        let eng = make_engine(50 * 1024 * 1024 * 1024, None);
        let t0 = 1_767_250_000_000u64;

        // Expired (> 15s ago) -> no attribution
        eng.record_partial_fetch_at(t0, 1001, r"GameA\Data\a.pak", 10 * 1024 * 1024);
        assert!(eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 20_000,
                pid: 1001,
                faulting_app_path: r"D:\Games\GameA\game.exe".into(),
                exception_code: None,
            })
            .is_none());

        // Empty LCA guardrail: exe in GameB, data in GameC -> must NOT promote managed root ""
        eng.record_partial_fetch_at(t0 + 30_000, 2002, r"GameC\Assets\pack1.bin", 10 * 1024 * 1024);
        let dec = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 31_000,
                pid: 2002,
                faulting_app_path: r"D:\Games\GameB\launcher.exe".into(),
                exception_code: None,
            })
            .expect("should fall back to file parent dir, not managed root");
        match dec {
            AttributionDecision::PromoteWholeOnly { rule, .. } => {
                assert_eq!(rule.game_root, r"gamec\assets");
                assert!(!rule.game_root.is_empty());
            }
            other => panic!("unexpected {:?}", other),
        }

        // Out-of-root exe (e.g. C:\Program Files\...) -> falls back to file parent dir
        eng.record_partial_fetch_at(t0 + 40_000, 3003, r"GameD\Paks\x.ucas", 20 * 1024 * 1024);
        let dec2 = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 41_000,
                pid: 3003,
                faulting_app_path: r"C:\Program Files\Launcher\game.exe".into(),
                exception_code: None,
            })
            .expect("out-of-root exe should attribute to file parent dir");
        match dec2 {
            AttributionDecision::PromoteWholeOnly { rule, .. } => {
                assert_eq!(rule.game_root, r"gamed\paks");
                assert_eq!(rule.ext, ".ucas");
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn test_pid4_readahead_fallback_depth_limit() {
        let eng = make_engine(50 * 1024 * 1024 * 1024, None);
        let t0 = 1_767_250_000_000u64;

        // PID 4 read-ahead for UE layout: exe depth 4 (a\b\binaries\win64), lca depth 2 (a\b) -> ascent = 2 (OK)
        eng.record_partial_fetch_at(t0, 4, r"a\b\content\paks\chunk.pak", 100 * 1024 * 1024);
        let ok_dec = eng.handle_crash_event(CrashEvent {
            event_id: 1000,
            timestamp_ms: t0 + 1_000,
            pid: 9999,
            faulting_app_path: r"D:\Games\a\b\binaries\win64\app.exe".into(),
            exception_code: Some("0xc0000005".into()),
        });
        assert!(matches!(
            ok_dec,
            Some(AttributionDecision::PromoteWholeOnly { ref rule, .. })
                if rule.game_root == r"a\b" && rule.ext == ".pak"
        ));

        // Sibling game under shared launcher dir: exe depth 4 (wegame\rail\game1\bin),
        // file in wegame\rail\game2\data -> LCA is wegame\rail (depth 2, ascent = 2... wait:
        // deeper exe wegame\rail\game1\bin\win64 has depth 5 -> ascent 3 > 2 -> REJECTED!)
        eng.record_partial_fetch_at(
            t0 + 20_000,
            4,
            r"wegame\rail\game2\data\other.pak",
            50 * 1024 * 1024,
        );
        let rejected = eng.handle_crash_event(CrashEvent {
            event_id: 1000,
            timestamp_ms: t0 + 21_000,
            pid: 8888,
            faulting_app_path: r"D:\Games\wegame\rail\game1\bin\win64\app.exe".into(),
            exception_code: None,
        });
        assert!(rejected.is_none());
    }

    #[test]
    fn test_oversized_file_safety_valve_and_persistence_corrupt_fallback() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_heal_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        // max_cache = 10 GiB -> 20% safety valve = 2 GiB
        let max_cache = 10 * 1024 * 1024 * 1024u64;
        let eng = make_engine(max_cache, Some(tmp.clone()));
        let t0 = 1_767_250_000_000u64;

        // 3 GiB file (> 2 GiB threshold) -> triggers AutoPassthrough, NOT WholeOnly
        eng.record_partial_fetch_at(
            t0,
            5555,
            r"GiantGame\Content\Paks\huge.pak",
            3 * 1024 * 1024 * 1024,
        );
        let dec = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 1_000,
                pid: 5555,
                faulting_app_path: r"D:\Games\GiantGame\giant.exe".into(),
                exception_code: Some("0xc0000005".into()),
            })
            .expect("oversized file should trigger safety valve");
        assert!(matches!(dec, AttributionDecision::AutoPassthrough { .. }));
        assert!(!eng.is_whole_only(r"GiantGame\Content\Paks\huge.pak"));
        assert_eq!(eng.rules_snapshot().len(), 0);
        assert_eq!(eng.auto_passthrough_snapshot().len(), 1);

        // Normal file (500 MiB <= 2 GiB) -> WholeOnly & persisted
        eng.record_partial_fetch_at(t0 + 20_000, 6666, r"SmallGame\Data\a.wad.client", 500 * 1024 * 1024);
        let dec2 = eng
            .handle_crash_event(CrashEvent {
                event_id: 1000,
                timestamp_ms: t0 + 21_000,
                pid: 6666,
                faulting_app_path: r"D:\Games\SmallGame\game.exe".into(),
                exception_code: Some("0xc0000005".into()),
            })
            .unwrap();
        assert!(matches!(dec2, AttributionDecision::PromoteWholeOnly { .. }));

        // Reload from disk -> rules & auto_passthrough survive reboot
        let eng2 = make_engine(max_cache, Some(tmp.clone()));
        assert!(eng2.is_whole_only(r"SmallGame\Data\b.wad.client"));
        assert_eq!(eng2.auto_passthrough_snapshot().len(), 1);

        // Corrupt file -> silently degrades to empty set
        fs::write(&tmp, "{not valid json!!!").unwrap();
        let eng3 = make_engine(max_cache, Some(tmp.clone()));
        assert!(!eng3.has_rules());
        assert!(eng3.rules_snapshot().is_empty());
        assert!(eng3.auto_passthrough_snapshot().is_empty());

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn test_parse_event_1000_xml() {
        let xml = r#"<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'>
            <System>
                <EventID>1000</EventID>
                <TimeCreated SystemTime='2026-12-31T23:52:15.5000000Z'/>
                <EventRecordID>123456</EventRecordID>
            </System>
            <EventData>
                <Data>League of Legends.exe</Data>
                <Data>14.24.0.0</Data>
                <Data>67500000</Data>
                <Data>League of Legends.exe</Data>
                <Data>14.24.0.0</Data>
                <Data>67500000</Data>
                <Data>c0000005</Data>
                <Data>0000000000123456</Data>
                <Data>0x1a2b</Data>
                <Data>01db500000000000</Data>
                <Data>D:\Games\WeGameApps\rail_apps\英雄联盟(26)\Game\League of Legends.exe</Data>
            </EventData>
        </Event>"#;
        let (rec_id, ev) = parse_application_event_xml(xml);
        assert_eq!(rec_id, 123456);
        let ev = ev.expect("Event 1000 must parse");
        assert_eq!(ev.event_id, 1000);
        assert_eq!(ev.pid, 0x1a2b);
        assert_eq!(ev.exception_code.as_deref(), Some("c0000005"));
        assert!(ev.faulting_app_path.ends_with("League of Legends.exe"));
    }
}
