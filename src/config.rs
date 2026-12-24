use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// High-level user-facing protection profile preset.
/// Individual advanced parameters in `config.toml` or CLI still override defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectionProfile {
    Performance,
    Balanced,
    Eco,
}

impl ProtectionProfile {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "performance" | "perf" | "fast" => Self::Performance,
            "eco" | "saver" | "strict" | "tbw" => Self::Eco,
            _ => Self::Balanced,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Balanced => "balanced",
            Self::Eco => "eco",
        }
    }

    pub fn default_daily_budget_mb(self) -> u64 {
        match self {
            Self::Performance => 51200, // 50 GiB
            Self::Balanced => 20480,    // 20 GiB
            Self::Eco => 10240,         // 10 GiB
        }
    }

    pub fn default_min_residency_secs(self) -> u64 {
        match self {
            Self::Performance => 60,
            Self::Balanced => 120,
            Self::Eco => 240,
        }
    }
}

fn default_profile_str() -> String {
    "balanced".to_string()
}

/// Configurable protection profile preset (`[[profiles]]` in `config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProfilePreset {
    pub id: String,
    pub label: String,
    pub label_en: String,
    pub daily_budget_mb: u64,
    pub min_residency_secs: u64,
}

/// Configurable `[pin]` quick preset (`[[pin_presets]]` in `config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PinPreset {
    pub id: String,
    pub label: String,
    pub label_en: String,
    pub extensions: Vec<String>,
    pub paths: Vec<String>,
}

pub fn default_profiles() -> Vec<ProfilePreset> {
    vec![
        ProfilePreset {
            id: "performance".into(),
            label: "极速性能".into(),
            label_en: "Performance".into(),
            daily_budget_mb: 51200,
            min_residency_secs: 60,
        },
        ProfilePreset {
            id: "balanced".into(),
            label: "均衡护盘".into(),
            label_en: "Balanced".into(),
            daily_budget_mb: 20480,
            min_residency_secs: 120,
        },
        ProfilePreset {
            id: "eco".into(),
            label: "极致省盘".into(),
            label_en: "Eco".into(),
            daily_budget_mb: 10240,
            min_residency_secs: 240,
        },
    ]
}

pub fn default_pin_presets() -> Vec<PinPreset> {
    vec![
        PinPreset {
            id: "saves".into(),
            label: "存档与配置".into(),
            label_en: "Saves & Configs".into(),
            extensions: vec![
                ".ini".into(),
                ".cfg".into(),
                ".json".into(),
                ".toml".into(),
                ".sav".into(),
                ".save".into(),
            ],
            paths: vec!["config/".into(), "saves/".into()],
        },
        PinPreset {
            id: "shaders".into(),
            label: "程序与着色器".into(),
            label_en: "Binaries & Shaders".into(),
            extensions: vec![
                ".exe".into(),
                ".dll".into(),
                ".dxbc".into(),
                ".pso".into(),
            ],
            paths: vec!["shaders/".into()],
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TideConfig {
    #[serde(default = "default_profile_str")]
    pub profile: String,
    #[serde(default)]
    pub profiles: Vec<ProfilePreset>,
    #[serde(default)]
    pub pin_presets: Vec<PinPreset>,
    pub mount: MountSection,
    pub writeback: WritebackSection,
    pub reconcile: ReconcileSection,
    pub cache: CacheSection,
    pub tbw: TbwSection,
    pub logging: LoggingSection,
}

impl Default for TideConfig {
    fn default() -> Self {
        Self {
            profile: default_profile_str(),
            profiles: Vec::new(),
            pin_presets: Vec::new(),
            mount: MountSection::default(),
            writeback: WritebackSection::default(),
            reconcile: ReconcileSection::default(),
            cache: CacheSection::default(),
            tbw: TbwSection::default(),
            logging: LoggingSection::default(),
        }
    }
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
            // 0 = auto-detect clamp(cores / 2, 2, 8)
            workers: 0,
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
    pub state_persist_interval_secs: u64,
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

    pub fn protection_profile(&self) -> ProtectionProfile {
        ProtectionProfile::parse(&self.profile)
    }

    pub fn effective_profiles(&self) -> Vec<ProfilePreset> {
        let custom: Vec<ProfilePreset> = self
            .profiles
            .iter()
            .filter(|p| !p.id.trim().is_empty())
            .cloned()
            .collect();
        if custom.is_empty() {
            default_profiles()
        } else {
            custom
        }
    }

    pub fn effective_pin_presets(&self) -> Vec<PinPreset> {
        let custom: Vec<PinPreset> = self
            .pin_presets
            .iter()
            .filter(|p| !p.id.trim().is_empty())
            .cloned()
            .collect();
        if custom.is_empty() {
            default_pin_presets()
        } else {
            custom
        }
    }

    pub fn default_template() -> &'static str {
        r#"# TideCache Configuration
# Protection profile: "performance" | "balanced" | "eco" (or any custom [[profiles]] id)
# Advanced tuning knobs (watermarks, workers, residency, logging) are managed automatically
# and remain optional overrides if needed.
profile = "balanced"

[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
rules_file = "%APPDATA%\\TideCache\\rules.toml"

[writeback]
enabled = true

[reconcile]
# 0 = event-driven via ColdStoreWatcher (lets idle HDD spin down)
interval_secs = 0

[cache]
max_cache_mb = 51200

[tbw]
daily_budget_mb = 20480

# Protection profile presets shown in the dashboard.
# Edit existing entries or append new [[profiles]] blocks directly.
[[profiles]]
id = "performance"
label = "极速性能"
label_en = "Performance"
daily_budget_mb = 51200
min_residency_secs = 60

[[profiles]]
id = "balanced"
label = "均衡护盘"
label_en = "Balanced"
daily_budget_mb = 20480
min_residency_secs = 120

[[profiles]]
id = "eco"
label = "极致省盘"
label_en = "Eco"
daily_budget_mb = 10240
min_residency_secs = 240

# Quick [pin] preset buttons shown in Rules & Config.
# Edit existing entries or append new [[pin_presets]] blocks directly.
[[pin_presets]]
id = "saves"
label = "存档与配置"
label_en = "Saves & Configs"
extensions = [".ini", ".cfg", ".json", ".toml", ".sav", ".save"]
paths = ["config/", "saves/"]

[[pin_presets]]
id = "shaders"
label = "程序与着色器"
label_en = "Binaries & Shaders"
extensions = [".exe", ".dll", ".dxbc", ".pso"]
paths = ["shaders/"]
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
        assert_eq!(cfg.mount.workers, 0);
        assert!((2..=8).contains(&cfg.effective_workers()));
        assert_eq!(cfg.protection_profile(), ProtectionProfile::Balanced);
        assert_eq!(cfg.cache.max_cache_mb, 51200);
        assert!(cfg.writeback.enabled);
        assert_eq!(cfg.logging.max_files, 3);
        assert_eq!(cfg.profiles.len(), 3);
        assert_eq!(cfg.pin_presets.len(), 2);
        assert!(cfg.mount.rules_file.is_some());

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

    #[test]
    fn test_legacy_and_malformed_config_fault_tolerance() {
        // Legacy config containing removed `never_cache_idle_secs` and unknown profile
        // must still parse cleanly and fall back to safe defaults.
        let legacy = r#"
profile = "invalid_garbage_mode"
[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
workers = 0

[cache]
max_cache_mb = 20480
never_cache_idle_secs = 30
unknown_future_key = 123
"#;
        let cfg = TideConfig::from_toml_str(legacy).unwrap();
        assert_eq!(cfg.protection_profile(), ProtectionProfile::Balanced);
        assert!((2..=8).contains(&cfg.effective_workers()));
        assert_eq!(cfg.cache.max_cache_mb, 20480);
        assert_eq!(cfg.cache.high_watermark, 85);
        assert_eq!(cfg.cache.low_watermark, 70);
        assert_eq!(cfg.cache.emergency_watermark, 95);
        assert!(cfg.writeback.enabled);

        // Broken TOML syntax must return Err rather than panic
        assert!(TideConfig::from_toml_str("[mount\ncold_store = ???").is_err());
    }

    #[test]
    fn test_custom_profiles_and_pin_presets_with_default_fallback() {
        let defaults = TideConfig::default();
        assert_eq!(defaults.effective_profiles().len(), 3);
        assert_eq!(defaults.effective_pin_presets().len(), 2);

        let custom_toml = r#"
profile = "night_dl"

[[profiles]]
id = "night_dl"
label = "挂机下载"
label_en = "Night Download"
daily_budget_mb = 102400
min_residency_secs = 30

[[pin_presets]]
id = "unreal"
label = "虚幻存档"
label_en = "UE Saves"
extensions = [".sav", ".ini"]
paths = ["Saved/"]
"#;
        let cfg = TideConfig::from_toml_str(custom_toml).unwrap();
        let profs = cfg.effective_profiles();
        assert_eq!(profs.len(), 1);
        assert_eq!(profs[0].id, "night_dl");
        assert_eq!(profs[0].daily_budget_mb, 102400);
        let pins = cfg.effective_pin_presets();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].id, "unreal");
        assert_eq!(pins[0].extensions, vec![".sav", ".ini"]);
        assert_eq!(pins[0].paths, vec!["Saved/"]);
    }
}
