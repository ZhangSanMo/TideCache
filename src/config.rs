use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TideConfig {
    pub mount: MountSection,
    pub entry: EntrySection,
    pub writeback: WritebackSection,
    pub reconcile: ReconcileSection,
    pub cache: CacheSection,
    pub tbw: TbwSection,
    pub logging: LoggingSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MountSection {
    pub entry_path: Option<PathBuf>,
    pub cold_store: Option<PathBuf>,
    pub sync_root: Option<PathBuf>,
    pub workers: usize,
}

impl Default for MountSection {
    fn default() -> Self {
        Self {
            entry_path: None,
            cold_store: None,
            sync_root: None,
            // 0 = auto-detect clamp(cores / 4, 2, 4)
            workers: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EntrySection {
    /// Startup & idle resting mode: "cold" (default, 0-TBW updates) or "hot".
    pub default_mode: String,
    /// Auto-switch Cold -> Hot when any GUI process inside `entry_path` or `cold_store` creates a window.
    pub auto_hot_on_launch: bool,
    /// Seconds after all tracked in-directory processes exit before auto-returning Hot -> Cold (0 disables).
    pub auto_cold_delay_secs: u64,
    /// Relative subdirectories or path-aware globs (`*`, `**`, `?`, case-insensitive, e.g.
    /// `Logs`, `**/Game/Logs`) permanently bypassed to HDD via NTFS Junctions inside `sync_root`.
    pub passthrough_dirs: Vec<String>,
}

impl Default for EntrySection {
    fn default() -> Self {
        Self {
            default_mode: "cold".to_string(),
            auto_hot_on_launch: true,
            auto_cold_delay_secs: 30,
            passthrough_dirs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WritebackSection {
    pub enabled: bool,
    pub debounce_ms: u64,
}

impl Default for WritebackSection {
    fn default() -> Self {
        Self {
            enabled: true,
            debounce_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReconcileSection {
    pub interval_secs: u64,
    /// Passive event-driven `ReadDirectoryChangesW` watcher on `cold_store` (default `true`).
    /// Syncs external HDD edits/deletes automatically without polling or waking idle HDDs.
    pub watch_cold_store: bool,
}

impl Default for ReconcileSection {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            watch_cold_store: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSection {
    pub max_cache_mb: u64,
    /// Shared RAM read-ahead cache ceiling in MiB (0 = auto: clamp(total_ram / 64, 64, 512)).
    /// Lazily allocated on sequential cold reads and pruned after idle TTL.
    pub ram_cache_mb: u64,
    pub high_watermark: u8,
    pub low_watermark: u8,
    pub emergency_watermark: u8,
    pub min_residency_secs: u64,
    pub freq_cooldown_ms: u64,
    pub evict_interval_secs: u64,
    pub heat_state_file: Option<PathBuf>,
}

impl Default for CacheSection {
    fn default() -> Self {
        Self {
            max_cache_mb: 0,
            ram_cache_mb: 0,
            high_watermark: 85,
            low_watermark: 70,
            emergency_watermark: 95,
            min_residency_secs: 120,
            freq_cooldown_ms: 1000,
            evict_interval_secs: 10,
            heat_state_file: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TbwSection {
    pub state_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingSection {
    pub level: String,
    pub dir: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub max_file_mb: u64,
    pub max_files: usize,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            dir: Some(PathBuf::from(r"%LOCALAPPDATA%\TideCache\logs")),
            file: None,
            max_file_mb: 5,
            max_files: 3,
        }
    }
}

impl TideConfig {
    pub fn default_config_path() -> PathBuf {
        if let Some(base) = std::env::var_os("APPDATA") {
            PathBuf::from(base).join("TideCache").join("config.toml")
        } else {
            std::env::temp_dir().join("TideCache").join("config.toml")
        }
    }

    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        Self::from_toml_str(&raw)
            .with_context(|| format!("failed to parse config file {}", path.display()))
    }

    pub fn from_toml_str(input: &str) -> Result<Self> {
        let mut cfg: Self = toml::from_str(input)?;
        cfg.expand_all_paths();
        Ok(cfg)
    }

    pub fn expand_all_paths(&mut self) {
        self.mount.entry_path = self.mount.entry_path.take().map(expand_env_path);
        self.mount.cold_store = self.mount.cold_store.take().map(expand_env_path);
        self.mount.sync_root = self.mount.sync_root.take().map(expand_env_path);
        self.cache.heat_state_file = self.cache.heat_state_file.take().map(expand_env_path);
        self.tbw.state_file = self.tbw.state_file.take().map(expand_env_path);
        self.logging.dir = self.logging.dir.take().map(expand_env_path);
        self.logging.file = self.logging.file.take().map(expand_env_path);
    }

    /// Resolve effective worker count (0 = auto: clamp(cores / 4, 2, 4), tuned for single-spindle HDD).
    pub fn effective_workers(&self) -> usize {
        if self.mount.workers > 0 {
            self.mount.workers
        } else {
            let cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(8);
            (cores / 4).clamp(2, 4)
        }
    }

    /// Resolve effective shared RAM read-ahead cache ceiling in MiB.
    /// `0` = auto-scale to `clamp(total_phys_ram / 64, 64, 512)` (e.g. 256 MiB on 16 GiB, 512 MiB on 32 GiB).
    /// Lazily allocated on demand; explicit config allows up to 4096 MiB.
    pub fn effective_ram_cache_mb(&self) -> u64 {
        if self.cache.ram_cache_mb > 0 {
            self.cache.ram_cache_mb.clamp(16, 4096)
        } else {
            #[cfg(windows)]
            {
                use windows::Win32::System::SystemInformation::{
                    GlobalMemoryStatusEx, MEMORYSTATUSEX,
                };
                let mut status = MEMORYSTATUSEX {
                    dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                    ..Default::default()
                };
                if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() && status.ullTotalPhys > 0 {
                    let total_mb = status.ullTotalPhys / (1024 * 1024);
                    return (total_mb / 64).clamp(64, 512);
                }
            }
            128
        }
    }

    pub fn default_template() -> &'static str {
        r#"# TideCache Configuration

[mount]
# Fixed NTFS Directory Junction exposed to apps/launchers (same HDD volume as cold_store)
entry_path = "F:\\Games"
cold_store = "F:\\TideCacheCold\\Games"
sync_root = "E:\\TideCacheRoot"

[entry]
# Startup & idle resting mode: "cold" (default, 0-TBW updates) or "hot"
default_mode = "cold"
# Auto-switch Cold -> Hot when an in-directory GUI process opens its first window
auto_hot_on_launch = true
# Seconds after all tracked in-directory processes exit before auto-returning Hot -> Cold (0 disables)
auto_cold_delay_secs = 30
# Subdirectories or path-aware globs (*, **, ?) permanently bypassed to HDD via NTFS Junctions inside sync_root
passthrough_dirs = []

[writeback]
enabled = true

[reconcile]
# 0 = event-driven via ColdStoreWatcher (lets idle HDD spin down)
interval_secs = 0

[cache]
max_cache_mb = 51200
"#
    }
}

/// Expand `%VAR%` environment placeholders inside a path string.
pub fn expand_env_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(var);
                    out.push('%');
                }
            } else {
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

pub fn expand_env_path(p: PathBuf) -> PathBuf {
    match p.to_str() {
        Some(s) => PathBuf::from(expand_env_str(s)),
        None => p,
    }
}

/// Optional CLI overrides for `mount` so precedence is strictly `CLI > config.toml > defaults`.
#[derive(Debug, Default, Clone)]
pub struct MountCliOverrides {
    pub entry_path: Option<PathBuf>,
    pub entry_default_mode: Option<String>,
    pub cold_store: Option<PathBuf>,
    pub sync_root: Option<PathBuf>,
    pub workers: Option<usize>,
    pub enable_writeback: Option<bool>,
    pub debounce_ms: Option<u64>,
    pub verbose: bool,
    pub log_level: Option<String>,
    pub log_dir: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub reconcile_interval_secs: Option<u64>,
    pub max_cache_mb: Option<u64>,
    pub high_watermark: Option<u8>,
    pub low_watermark: Option<u8>,
    pub emergency_watermark: Option<u8>,
    pub min_residency_secs: Option<u64>,
    pub freq_cooldown_ms: Option<u64>,
    pub tbw_state_file: Option<PathBuf>,
    pub heat_state_file: Option<PathBuf>,
    pub evict_interval_secs: Option<u64>,
}

/// Apply CLI overrides onto a loaded `TideConfig` (`CLI > config.toml > defaults`).
pub fn apply_overrides(mut cfg: TideConfig, ov: &MountCliOverrides) -> TideConfig {
    if let Some(ref p) = ov.entry_path {
        cfg.mount.entry_path = Some(expand_env_path(p.clone()));
    }
    if let Some(ref m) = ov.entry_default_mode {
        cfg.entry.default_mode = m.clone();
    }
    if let Some(ref p) = ov.cold_store {
        cfg.mount.cold_store = Some(expand_env_path(p.clone()));
    }
    if let Some(ref p) = ov.sync_root {
        cfg.mount.sync_root = Some(expand_env_path(p.clone()));
    }
    if let Some(v) = ov.workers {
        cfg.mount.workers = v;
    }
    if let Some(v) = ov.enable_writeback {
        cfg.writeback.enabled = v;
    }
    if let Some(v) = ov.debounce_ms {
        cfg.writeback.debounce_ms = v;
    }
    if let Some(v) = ov.reconcile_interval_secs {
        cfg.reconcile.interval_secs = v;
    }
    if let Some(v) = ov.max_cache_mb {
        cfg.cache.max_cache_mb = v;
    }
    if let Some(v) = ov.high_watermark {
        cfg.cache.high_watermark = v;
    }
    if let Some(v) = ov.low_watermark {
        cfg.cache.low_watermark = v;
    }
    if let Some(v) = ov.emergency_watermark {
        cfg.cache.emergency_watermark = v;
    }
    if let Some(v) = ov.min_residency_secs {
        cfg.cache.min_residency_secs = v;
    }
    if let Some(v) = ov.freq_cooldown_ms {
        cfg.cache.freq_cooldown_ms = v;
    }
    if let Some(v) = ov.evict_interval_secs {
        cfg.cache.evict_interval_secs = v;
    }
    if let Some(ref p) = ov.heat_state_file {
        cfg.cache.heat_state_file = Some(expand_env_path(p.clone()));
    }
    if let Some(ref p) = ov.tbw_state_file {
        cfg.tbw.state_file = Some(expand_env_path(p.clone()));
    }
    if ov.verbose {
        cfg.logging.level = "debug".to_string();
    } else if let Some(ref lvl) = ov.log_level {
        cfg.logging.level = lvl.clone();
    }
    if let Some(ref p) = ov.log_dir {
        cfg.logging.dir = Some(expand_env_path(p.clone()));
    }
    if let Some(ref p) = ov.log_file {
        cfg.logging.file = Some(expand_env_path(p.clone()));
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_default_template_and_precedence() {
        let cfg = TideConfig::from_toml_str(TideConfig::default_template()).unwrap();
        assert_eq!(cfg.mount.workers, 0);
        assert!((2..=8).contains(&cfg.effective_workers()));
        assert_eq!(cfg.cache.max_cache_mb, 51200);
        assert!(cfg.writeback.enabled);
        assert_eq!(cfg.logging.max_files, 3);
        assert_eq!(cfg.entry.default_mode, "cold");
        assert!(cfg.entry.auto_hot_on_launch);
        assert_eq!(cfg.entry.auto_cold_delay_secs, 30);

        let ov = MountCliOverrides {
            workers: Some(8),
            max_cache_mb: Some(1024),
            log_level: Some("warn".to_string()),
            ..Default::default()
        };
        let merged = apply_overrides(cfg, &ov);
        assert_eq!(merged.effective_workers(), 8);
        assert_eq!(merged.cache.max_cache_mb, 1024);
        assert_eq!(merged.logging.level, "warn");
        // Untouched field stays from defaults/config.toml
        assert_eq!(merged.cache.high_watermark, 85);
    }

    #[test]
    fn test_env_expansion() {
        std::env::set_var("TIDECACHE_TEST_DIR", r"C:\TempTC");
        let expanded = expand_env_str(r"%TIDECACHE_TEST_DIR%\logs");
        assert_eq!(expanded, r"C:\TempTC\logs");
        std::env::remove_var("TIDECACHE_TEST_DIR");

        // Unknown var stays verbatim
        assert_eq!(expand_env_str(r"%NO_SUCH_VAR_XYZ%\a"), r"%NO_SUCH_VAR_XYZ%\a");
    }

    #[test]
    fn test_legacy_and_malformed_config_fault_tolerance() {
        // Legacy config containing removed keys must still parse cleanly and ignore unknown keys.
        let legacy = r#"
profile = "balanced"
[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
rules_file = "C:\\rules.toml"
random_align_kb = 16
workers = 0

[entry]
use_usn_sync = true

[cache]
max_cache_mb = 20480
state_persist_interval_secs = 600
unknown_future_key = 123

[tbw]
daily_budget_mb = 20480
"#;
        let cfg = TideConfig::from_toml_str(legacy).unwrap();
        assert!((2..=8).contains(&cfg.effective_workers()));
        assert_eq!(cfg.cache.max_cache_mb, 20480);
        assert_eq!(cfg.cache.high_watermark, 85);
        assert_eq!(cfg.cache.low_watermark, 70);
        assert_eq!(cfg.cache.emergency_watermark, 95);
        assert!(cfg.writeback.enabled);

        // Broken TOML syntax must return Err rather than panic
        assert!(TideConfig::from_toml_str("[mount\ncold_store = ???").is_err());
    }
}
