use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TideConfig {
    pub mount: MountSection,
    pub writeback: WritebackSection,
    pub reconcile: ReconcileSection,
    pub cache: CacheSection,
    pub tbw: TbwSection,
    pub logging: LoggingSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MountSection {
    pub cold_store: Option<PathBuf>,
    pub sync_root: Option<PathBuf>,
    pub workers: usize,
    pub random_align_kb: u64,
    pub rules_file: Option<PathBuf>,
}

impl Default for MountSection {
    fn default() -> Self {
        Self {
            cold_store: None,
            sync_root: None,
            workers: 4,
            random_align_kb: 4,
            rules_file: None,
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
            enabled: false,
            debounce_ms: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReconcileSection {
    pub interval_secs: u64,
}

impl Default for ReconcileSection {
    fn default() -> Self {
        Self { interval_secs: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSection {
    pub max_cache_mb: u64,
    pub high_watermark: u8,
    pub low_watermark: u8,
    pub emergency_watermark: u8,
    pub min_residency_secs: u64,
    pub never_cache_idle_secs: u64,
    pub freq_cooldown_ms: u64,
    pub evict_interval_secs: u64,
    pub heat_state_file: Option<PathBuf>,
    pub state_persist_interval_secs: u64,
}

impl Default for CacheSection {
    fn default() -> Self {
        Self {
            max_cache_mb: 0,
            high_watermark: 85,
            low_watermark: 70,
            emergency_watermark: 95,
            min_residency_secs: 60,
            never_cache_idle_secs: 30,
            freq_cooldown_ms: 1000,
            evict_interval_secs: 10,
            heat_state_file: None,
            state_persist_interval_secs: 1800,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TbwSection {
    pub daily_budget_mb: u64,
    pub state_file: Option<PathBuf>,
}

impl Default for TbwSection {
    fn default() -> Self {
        Self {
            daily_budget_mb: 0,
            state_file: None,
        }
    }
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
        self.mount.cold_store = self.mount.cold_store.take().map(expand_env_path);
        self.mount.sync_root = self.mount.sync_root.take().map(expand_env_path);
        self.mount.rules_file = self.mount.rules_file.take().map(expand_env_path);
        self.cache.heat_state_file = self.cache.heat_state_file.take().map(expand_env_path);
        self.tbw.state_file = self.tbw.state_file.take().map(expand_env_path);
        self.logging.dir = self.logging.dir.take().map(expand_env_path);
        self.logging.file = self.logging.file.take().map(expand_env_path);
    }

    pub fn default_template() -> &'static str {
        r#"[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
workers = 4
# Adaptive slow-start always begins at 4 KiB (zero backward pad) and ramps up to 256 KiB on proven sequential streams
random_align_kb = 4
# rules_file = "E:\\TideCache\\rules.toml"

[writeback]
enabled = true
debounce_ms = 1500

[reconcile]
interval_secs = 60

[cache]
max_cache_mb = 51200
high_watermark = 85
low_watermark = 70
emergency_watermark = 95
min_residency_secs = 120
never_cache_idle_secs = 30
freq_cooldown_ms = 1000
evict_interval_secs = 10
# heat_state_file = "F:\\Games\\.tidecache_heat.state"
state_persist_interval_secs = 1800

[tbw]
daily_budget_mb = 20480
# state_file = "F:\\Games\\.tidecache_tbw.state"

[logging]
level = "info" # off | error | warn | info | debug
dir = "%LOCALAPPDATA%\\TideCache\\logs"
max_file_mb = 5
max_files = 3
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
    pub cold_store: Option<PathBuf>,
    pub sync_root: Option<PathBuf>,
    pub workers: Option<usize>,
    pub random_align_kb: Option<u64>,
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
    pub never_cache_idle_secs: Option<u64>,
    pub freq_cooldown_ms: Option<u64>,
    pub daily_tbw_budget_mb: Option<u64>,
    pub tbw_state_file: Option<PathBuf>,
    pub heat_state_file: Option<PathBuf>,
    pub state_persist_interval_secs: Option<u64>,
    pub rules_file: Option<PathBuf>,
    pub evict_interval_secs: Option<u64>,
}

/// Apply CLI overrides onto a loaded `TideConfig` (`CLI > config.toml > defaults`).
pub fn apply_overrides(mut cfg: TideConfig, ov: &MountCliOverrides) -> TideConfig {
    if let Some(ref p) = ov.cold_store {
        cfg.mount.cold_store = Some(expand_env_path(p.clone()));
    }
    if let Some(ref p) = ov.sync_root {
        cfg.mount.sync_root = Some(expand_env_path(p.clone()));
    }
    if let Some(v) = ov.workers {
        cfg.mount.workers = v;
    }
    if let Some(v) = ov.random_align_kb {
        cfg.mount.random_align_kb = v;
    }
    if let Some(ref p) = ov.rules_file {
        cfg.mount.rules_file = Some(expand_env_path(p.clone()));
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
    if let Some(v) = ov.never_cache_idle_secs {
        cfg.cache.never_cache_idle_secs = v;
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
    if let Some(v) = ov.state_persist_interval_secs {
        cfg.cache.state_persist_interval_secs = v;
    }
    if let Some(v) = ov.daily_tbw_budget_mb {
        cfg.tbw.daily_budget_mb = v;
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
        assert_eq!(cfg.mount.workers, 4);
        assert_eq!(cfg.cache.max_cache_mb, 51200);
        assert!(cfg.writeback.enabled);
        assert_eq!(cfg.logging.max_files, 3);

        let ov = MountCliOverrides {
            workers: Some(8),
            max_cache_mb: Some(1024),
            log_level: Some("warn".to_string()),
            ..Default::default()
        };
        let merged = apply_overrides(cfg, &ov);
        assert_eq!(merged.mount.workers, 8);
        assert_eq!(merged.cache.max_cache_mb, 1024);
        assert_eq!(merged.logging.level, "warn");
        // Untouched field stays from config.toml
        assert_eq!(merged.cache.high_watermark, 85);
        assert_eq!(merged.tbw.daily_budget_mb, 20480);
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
}
